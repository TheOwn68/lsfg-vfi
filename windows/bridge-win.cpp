// Windows bridge using the lsfg-vk Windows fork backend directly. The fork
// drives generation on its own Vulkan device and exchanges images through
// Win32 handles, which avoids the broken cross-device external-memory path.

#include "lsfg-vk-backend/lsfgvk.hpp"
#include "lsfg-vk-common/vulkan/vulkan.hpp"
#include "lsfg-vk-common/vulkan/buffer.hpp"
#include "lsfg-vk-common/vulkan/command_buffer.hpp"
#include "lsfg-vk-common/vulkan/image.hpp"
#include "lsfg-vk-common/vulkan/timeline_semaphore.hpp"

#include <algorithm>
#include <array>
#include <chrono>
#include <cstdio>
#include <cstring>
#include <filesystem>
#include <iostream>
#include <optional>
#include <stdexcept>
#include <string>
#include <vector>
#include <windows.h>
#include <fcntl.h>
#include <io.h>

namespace {

struct Options {
    std::string dll;
    std::string gpu;
    uint32_t width{0};
    uint32_t height{0};
    uint32_t multiplier{2};
    float flow{0.5F};
    bool perf{true};
    bool fp16{false};
};

[[noreturn]] void fail(const std::string& message) {
    throw std::runtime_error(message);
}

Options parseArgs(int argc, char** argv) {
    Options opts;
    for (int i = 1; i < argc; ++i) {
        const std::string arg{argv[i]};
        auto value = [&](const char* name) -> std::string {
            if (i + 1 >= argc) fail(std::string(name) + " requires a value");
            return argv[++i];
        };
        if (arg == "--dll") opts.dll = value("--dll");
        else if (arg == "--gpu") opts.gpu = value("--gpu");
        else if (arg == "--width") opts.width = std::stoul(value("--width"));
        else if (arg == "--height") opts.height = std::stoul(value("--height"));
        else if (arg == "--multiplier") opts.multiplier = std::stoul(value("--multiplier"));
        else if (arg == "--flow") opts.flow = std::stof(value("--flow"));
        else if (arg == "--performance") opts.perf = true;
        else if (arg == "--no-performance") opts.perf = false;
        else if (arg == "--fp16") opts.fp16 = true;
        else if (arg == "--no-fp16") opts.fp16 = false;
        else if (arg == "--help") {
            std::cout << "Usage: bridge-win --dll PATH --width W --height H [options]\n";
            std::exit(EXIT_SUCCESS);
        } else fail("Unknown argument: " + arg);
    }
    if (opts.dll.empty()) fail("--dll is required");
    if (!std::filesystem::exists(opts.dll)) fail("DLL not found: " + opts.dll);
    if (!opts.width || !opts.height) fail("--width and --height are required");
    if (opts.multiplier < 2) fail("--multiplier must be >= 2");
    if (opts.flow < 0.25F || opts.flow > 1.0F) fail("--flow must be 0.25-1.0");
    return opts;
}

void readExact(uint8_t* data, size_t size) {
    size_t done{0};
    while (done < size) {
        const size_t n{std::fread(data + done, 1, size - done, stdin)};
        if (n == 0) fail("input ended early");
        done += n;
    }
}

void writeAll(const uint8_t* data, size_t size) {
    size_t done{0};
    while (done < size) {
        const size_t n{std::fwrite(data + done, 1, size - done, stdout)};
        if (n == 0) fail("Failed to write frame to stdout");
        done += n;
    }
}

} // namespace

int main(int argc, char** argv) {
    _setmode(_fileno(stdin), _O_BINARY);
    _setmode(_fileno(stdout), _O_BINARY);
    try {
        const Options opts{parseArgs(argc, argv)};
        const VkExtent2D extent{opts.width, opts.height};
        const size_t frameBytes{static_cast<size_t>(opts.width) * opts.height * 4};

        const vk::Vulkan vk{
            "lsfg-vfi", vk::version{1, 0, 0},
            "lsfg-vfi", vk::version{1, 0, 0},
            [&opts](const vk::VulkanInstanceFuncs fi,
                    const std::vector<VkPhysicalDevice>& devices) {
                if (opts.gpu.empty()) return devices.front();
                for (const auto& dev : devices) {
                    VkPhysicalDeviceProperties2 props{
                        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2};
                    fi.GetPhysicalDeviceProperties2(dev, &props);
                    if (opts.gpu == props.properties.deviceName) return dev;
                }
                fail("GPU not found: " + opts.gpu);
            }
        };

        HANDLE source0{}, source1{};
        std::cerr << "[bridge] creating source images\n";
        vk::Image frame0{vk, extent, VK_FORMAT_R8G8B8A8_UNORM,
            VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_SAMPLED_BIT,
            std::nullopt, &source0};
        vk::Image frame1{vk, extent, VK_FORMAT_R8G8B8A8_UNORM,
            VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_SAMPLED_BIT,
            std::nullopt, &source1};

        const uint32_t generated{opts.multiplier - 1};
        std::cerr << "[bridge] creating " << generated << " destination images\n";
        std::vector<vk::Image> destImages;
        std::vector<HANDLE> destHandles;
        for (uint32_t i = 0; i < generated; ++i) {
            HANDLE handle{};
            destImages.emplace_back(vk, extent, VK_FORMAT_R8G8B8A8_UNORM,
                VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_SAMPLED_BIT,
                std::nullopt, &handle);
            destHandles.push_back(handle);
        }

        std::cerr << "[bridge] creating timeline semaphore\n";
        HANDLE syncHandle{};
        vk::TimelineSemaphore sync{vk, 0, std::nullopt, &syncHandle};

        std::cerr << "[bridge] Windows fork backend init " << opts.width << "x" << opts.height
                  << " flow=" << opts.flow << " x" << opts.multiplier << "\n";
        lsfgvk::backend::Instance backend{
            [&opts](const std::string& name,
                    std::pair<const std::string&, const std::string&>,
                    const std::optional<std::string>&) {
                return opts.gpu.empty() || opts.gpu == name;
            },
            opts.dll, opts.fp16
        };
        auto& ctx = backend.openContext(
            std::make_pair(source0, source1), destHandles, syncHandle,
            opts.width, opts.height, false, 1.0F / opts.flow, opts.perf);

        std::vector<uint8_t> zeros(frameBytes);
        std::vector<vk::Buffer> uploadBuffers;
        std::vector<uint8_t*> uploadPtrs;
        for (int i = 0; i < 2; ++i) {
            uploadBuffers.emplace_back(vk, zeros.data(), frameBytes,
                                       VK_BUFFER_USAGE_TRANSFER_SRC_BIT);
            uploadPtrs.push_back(static_cast<uint8_t*>(uploadBuffers.back().map(vk)));
        }
        std::vector<vk::Buffer> readBuffers;
        std::vector<uint8_t*> readPtrs;
        for (uint32_t i = 0; i < generated; ++i) {
            readBuffers.emplace_back(vk, zeros.data(), frameBytes,
                                     VK_BUFFER_USAGE_TRANSFER_DST_BIT);
            readPtrs.push_back(static_cast<uint8_t*>(readBuffers.back().map(vk)));
        }

        std::vector<uint8_t> input(frameBytes);
        std::vector<uint8_t> output(frameBytes);
        uint64_t value{1};
        uint64_t frameIndex{0};
        const auto started{std::chrono::steady_clock::now()};
        while (true) {
            try {
                readExact(input.data(), input.size());
            } catch (const std::runtime_error&) {
                break;
            }
            vk::Image& dstImage{frameIndex % 2 == 0 ? frame0 : frame1};
            uint8_t* dstPtr{uploadPtrs[frameIndex % 2]};
            std::memcpy(dstPtr, input.data(), frameBytes);

            vk::CommandBuffer upload{vk};
            upload.begin(vk);
            upload.copyBufferToImage(vk, uploadBuffers[frameIndex % 2], dstImage);
            upload.end(vk);
            upload.submit(vk);

            sync.signal(vk, value++);
            backend.scheduleFrames(ctx);

            const bool first{frameIndex == 0};
            for (uint32_t i = 0; i < generated; ++i) {
                if (!sync.wait(vk, value++)) fail("timeline semaphore wait failed");
                if (first) continue; // hold the first frame like the Linux bridge
                vk::CommandBuffer read{vk};
                read.begin(vk);
                read.copyImageToBuffer(vk, destImages[i], readBuffers[i]);
                read.end(vk);
                read.submit(vk);
                vk.df().DeviceWaitIdle(vk.dev());
                std::memcpy(output.data(), readPtrs[i], frameBytes);
                writeAll(output.data(), output.size());
            }
            // Keep the first frame twice so output length stays N * multiplier.
            writeAll(input.data(), input.size());
            if (frameIndex == 0) writeAll(input.data(), input.size());
            ++frameIndex;
            if (frameIndex % 30 == 0) {
                const double secs{std::chrono::duration<double>(
                    std::chrono::steady_clock::now() - started).count()};
                std::cerr << "[bridge] " << frameIndex << " frames, "
                          << (frameIndex / secs) << " fps\n";
            }
        }
        backend.closeContext(ctx);
        std::cerr << "[bridge] Done: " << frameIndex << " input frames, "
                  << frameIndex * opts.multiplier << " output frames\n";
        return EXIT_SUCCESS;
    } catch (const std::exception& e) {
        std::cerr << "[bridge] Error: " << e.what() << "\n";
        return EXIT_FAILURE;
    }
}

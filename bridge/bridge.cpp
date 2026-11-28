// lsfg-vfi bridge — feeds raw RGBA frames through lsfg-vk frame generation.
// Original code (MIT). Calls the user-installed lsfg-vk pipeline library.
// No lsfg-vk source is contained in this repository.

#include <lsfg-vk/lsfgvk.hpp>
#include <vk>

#include <algorithm>
#include <array>
#include <chrono>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <iostream>
#include <memory>
#include <optional>
#include <stdexcept>
#include <string>
#include <string_view>
#include <thread>
#include <vector>

#include <fcntl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

#ifndef F_SETPIPE_SZ
#define F_SETPIPE_SZ 1031
#endif
#ifndef F_GETPIPE_SZ
#define F_GETPIPE_SZ 1032
#endif

#include "lsfg-vk-helper/vkhelper.hpp"

namespace {

struct Options {
    std::string dll;
    std::string gpu;
    bool bigPipes{false};
    std::string shmIn;
    std::string shmOut;
    uint64_t frameCount = 0;
    uint64_t frameOffset = 0;
    uint32_t width = 0;
    uint32_t height = 0;
    float flow = 0.5F;
    uint32_t multiplier = 2;
    bool performance = true;
    bool fp16 = false;
};

[[noreturn]] void fail(const std::string& message) {
    throw std::runtime_error(message);
}

Options parseArgs(int argc, char** argv) {
    Options opts;
    for (int i = 1; i < argc; i++) {
        const std::string arg{argv[i]};
        const auto needsValue = [&](const char* name) -> std::string {
            if (i + 1 >= argc) fail(std::string(name) + " requires a value");
            return argv[++i];
        };
        if (arg == "--dll") opts.dll = needsValue("--dll");
        else if (arg == "--gpu") opts.gpu = needsValue("--gpu");
        else if (arg == "--big-pipes") opts.bigPipes = true;
        else if (arg == "--shm-in") opts.shmIn = needsValue("--shm-in");
        else if (arg == "--shm-out") opts.shmOut = needsValue("--shm-out");
        else if (arg == "--frame-count") opts.frameCount = std::stoull(needsValue("--frame-count"));
        else if (arg == "--frame-offset") opts.frameOffset = std::stoull(needsValue("--frame-offset"));
        else if (arg == "--width") opts.width = static_cast<uint32_t>(std::stoul(needsValue("--width")));
        else if (arg == "--height") opts.height = static_cast<uint32_t>(std::stoul(needsValue("--height")));
        else if (arg == "--flow") opts.flow = std::stof(needsValue("--flow"));
        else if (arg == "--multiplier") opts.multiplier = static_cast<uint32_t>(std::stoul(needsValue("--multiplier")));
        else if (arg == "--performance") opts.performance = true;
        else if (arg == "--no-performance") opts.performance = false;
        else if (arg == "--fp16") opts.fp16 = true;
        else if (arg == "--no-fp16") opts.fp16 = false;
        else if (arg == "--help" || arg == "-h") {
            std::cout << "Usage: bridge --dll PATH --width W --height H [options]\n"
                      << "  --gpu NAME           Vulkan device name/PCI id\n"
                      << "  --flow FLOAT         Flow scale 0.25-1.0 (default 0.5)\n"
                      << "  --multiplier INT     Output frames per input (default 2)\n"
                      << "  --performance        Performance mode (default on)\n"
                      << "  --no-performance     Disable performance mode\n"
                      << "  --fp16 / --no-fp16   FP16 shaders (default off)\n";
            std::exit(EXIT_SUCCESS);
        } else {
            fail("Unknown argument: " + arg);
        }
    }
    if (opts.dll.empty()) fail("--dll is required");
    if (opts.width == 0 || opts.height == 0) fail("--width and --height are required");
    if (opts.flow < 0.25F || opts.flow > 1.0F) fail("--flow must be 0.25-1.0");
    if (opts.multiplier < 2) fail("--multiplier must be >= 2");
    if (!std::filesystem::exists(opts.dll)) fail("DLL not found: " + opts.dll);
    return opts;
}

vk::UniqueDevice createDevice(
    vk::detail::DispatchLoaderDynamic& dld,
    const vk::PhysicalDevice& physdev
) {
    constexpr std::array<const char*, 2> extensions{
        vk::KHRExternalMemoryFdExtensionName,
        vk::KHRExternalSemaphoreFdExtensionName
    };
    vk::PhysicalDeviceVulkan14Features vk14Info{
        .hostImageCopy = vk::True,
    };
    const vk::PhysicalDeviceVulkan12Features vk12Info{
        .pNext = &vk14Info,
        .timelineSemaphore = vk::True
    };
    const float queuePriority{1.0F};
    const vk::DeviceQueueCreateInfo queueInfo{
        .queueFamilyIndex = 0,
        .queueCount = 1,
        .pQueuePriorities = &queuePriority
    };
    const vk::DeviceCreateInfo deviceInfo{
        .pNext = &vk12Info,
        .queueCreateInfoCount = 1,
        .pQueueCreateInfos = &queueInfo,
        .enabledExtensionCount = static_cast<uint32_t>(extensions.size()),
        .ppEnabledExtensionNames = extensions.data(),
    };
    auto device{physdev.createDeviceUnique(deviceInfo, nullptr, dld)};
    dld.init(*device);
    return device;
}

std::pair<vk::UniqueImage, vk::UniqueDeviceMemory> importImage(
    const vk::detail::DispatchLoaderDynamic& dld,
    const vk::Device& device,
    const vk::PhysicalDevice& physdev,
    uint32_t width,
    uint32_t height,
    vk::Format format,
    uint32_t layers,
    int fd
) {
    auto image{vkhelper::createImage(
        dld, device, {width, height}, format, layers,
        vk::ImageUsageFlagBits::eHostTransfer, true
    )};
    const auto requirements{device.getImageMemoryRequirements(*image, dld)};

    const vk::MemoryDedicatedAllocateInfo dedicatedInfo{.image = *image};
    const vk::ImportMemoryFdInfoKHR importInfo{
        .pNext = &dedicatedInfo,
        .handleType = vk::ExternalMemoryHandleTypeFlagBits::eOpaqueFd,
        .fd = fd
    };
    auto memory{vkhelper::allocateMemory(
        dld, device, physdev, requirements.size, requirements.memoryTypeBits,
        false, &importInfo
    )};
    device.bindImageMemory(*image, *memory, 0, dld);
    return {std::move(image), std::move(memory)};
}

void transitionToGeneral(
    const vk::Device& device,
    const vk::detail::DispatchLoaderDynamic& dld,
    const vk::Image& image,
    uint32_t layers
) {
    const vk::HostImageLayoutTransitionInfo info{
        .image = image,
        .newLayout = vk::ImageLayout::eGeneral,
        .subresourceRange = {
            .aspectMask = vk::ImageAspectFlagBits::eColor,
            .levelCount = 1,
            .baseArrayLayer = 0,
            .layerCount = layers
        }
    };
    device.transitionImageLayout(info, dld);
}

void uploadFrame(
    const vk::Device& device,
    const vk::detail::DispatchLoaderDynamic& dld,
    const vk::Image& image,
    uint32_t width,
    uint32_t height,
    uint32_t layer,
    const std::vector<uint8_t>& pixels
) {
    const vk::MemoryToImageCopy region{
        .pHostPointer = pixels.data(),
        .imageSubresource = {
            .aspectMask = vk::ImageAspectFlagBits::eColor,
            .baseArrayLayer = layer,
            .layerCount = 1
        },
        .imageExtent = {width, height, 1}
    };
    const vk::CopyMemoryToImageInfo copyInfo{
        .dstImage = image,
        .dstImageLayout = vk::ImageLayout::eGeneral,
        .regionCount = 1,
        .pRegions = &region
    };
    device.copyMemoryToImage(copyInfo, dld);
}

void readbackFrame(
    const vk::Device& device,
    const vk::detail::DispatchLoaderDynamic& dld,
    const vk::Image& image,
    uint32_t width,
    uint32_t height,
    std::vector<uint8_t>& pixels
) {
    const vk::ImageToMemoryCopy region{
        .pHostPointer = pixels.data(),
        .imageSubresource = {
            .aspectMask = vk::ImageAspectFlagBits::eColor,
            .baseArrayLayer = 0,
            .layerCount = 1
        },
        .imageExtent = {width, height, 1}
    };
    const vk::CopyImageToMemoryInfo copyInfo{
        .srcImage = image,
        .srcImageLayout = vk::ImageLayout::eGeneral,
        .regionCount = 1,
        .pRegions = &region
    };
    device.copyImageToMemory(copyInfo, dld);
}

void writeAll(int fd, const std::vector<uint8_t>& data) {
    size_t offset{0};
    while (offset < data.size()) {
        const ssize_t written{::write(fd, data.data() + offset, data.size() - offset)};
        if (written <= 0) fail("Failed to write frame to stdout");
        offset += static_cast<size_t>(written);
    }
}

struct SharedWriter {
    int fd{-1};
    uint8_t* data{nullptr};
    size_t size{0};
    size_t offset{0};

    SharedWriter(const std::string& path, size_t bytes) {
        fd = ::open(path.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0600);
        if (fd < 0) fail("Cannot create shared output file: " + path);
        if (::ftruncate(fd, static_cast<off_t>(bytes)) != 0)
            fail("Cannot size shared output file");
        void* map = ::mmap(nullptr, bytes, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (map == MAP_FAILED) fail("Cannot mmap shared output file");
        data = static_cast<uint8_t*>(map);
        size = bytes;
    }

    void write(const std::vector<uint8_t>& frame) {
        if (offset + frame.size() > size) fail("Shared output buffer full");
        std::memcpy(data + offset, frame.data(), frame.size());
        offset += frame.size();
    }

    ~SharedWriter() {
        if (data) ::munmap(data, size);
        if (fd >= 0) ::close(fd);
    }
};

struct SharedReader {
    int fd{-1};
    uint8_t* data{nullptr};
    size_t mapped{0};

    explicit SharedReader(const std::string& path) {
        fd = ::open(path.c_str(), O_RDONLY);
        if (fd < 0) fail("Cannot open shared input file: " + path);
    }

    void grow(size_t bytes) {
        if (bytes <= mapped) return;
        if (data) ::munmap(data, mapped);
        void* map = ::mmap(nullptr, bytes, PROT_READ, MAP_PRIVATE, fd, 0);
        if (map == MAP_FAILED) fail("Cannot mmap shared input file");
        data = static_cast<uint8_t*>(map);
        mapped = bytes;
    }

    const uint8_t* frame(size_t index, size_t frameBytes) {
        const size_t needed{(index + 1) * frameBytes};
        struct stat st{};
        if (::fstat(fd, &st) != 0) fail("Cannot stat shared input file");
        // Wait for the decoder to write this frame (1ms poll). If the decoder
        // produced fewer frames than expected, give up instead of hanging.
        auto lastChange{std::chrono::steady_clock::now()};
        size_t lastSize{static_cast<size_t>(st.st_size)};
        while (static_cast<size_t>(st.st_size) < needed) {
            std::this_thread::sleep_for(std::chrono::milliseconds(1));
            if (::fstat(fd, &st) != 0) fail("Cannot stat shared input file");
            const size_t nowSize{static_cast<size_t>(st.st_size)};
            if (nowSize != lastSize) {
                lastSize = nowSize;
                lastChange = std::chrono::steady_clock::now();
            } else if (std::chrono::steady_clock::now() - lastChange >
                       std::chrono::seconds(10)) {
                fail("Decoder stopped before writing all frames (expected "
                     + std::to_string(index + 1) + ", got "
                     + std::to_string(nowSize / frameBytes) + ")");
            }
        }
        grow(needed);
        return data + index * frameBytes;
    }

    ~SharedReader() {
        if (data) ::munmap(data, mapped);
        if (fd >= 0) ::close(fd);
    }
};

bool readExact(int fd, std::vector<uint8_t>& data, size_t size) {
    size_t offset{0};
    while (offset < size) {
        const ssize_t n{::read(fd, data.data() + offset, size - offset)};
        if (n == 0) return false;
        if (n < 0) fail("Failed to read frame from stdin");
        offset += static_cast<size_t>(n);
    }
    return true;
}

} // namespace

int main(int argc, char** argv) {
    try {
        const Options opts{parseArgs(argc, argv)};

        vk::detail::DispatchLoaderDynamic dld{};
        auto vkInstance{vkhelper::createInstance(dld, "lsfg-vfi", vk::ApiVersion14)};
        auto physdev{vkhelper::findPhysicalDevice(dld, *vkInstance, opts.gpu)};
        auto device{createDevice(dld, physdev)};

        std::cerr << "[bridge] Initializing lsfg on " << opts.width << "x" << opts.height
                  << " flow=" << opts.flow << " x" << opts.multiplier
                  << " perf=" << (opts.performance ? "on" : "off")
                  << " fp16=" << (opts.fp16 ? "on" : "off") << "\n";

        const lsfgvk::Instance lsfgInstance{
            opts.gpu, std::filesystem::path(opts.dll), opts.fp16
        };
        lsfgvk::Context ctx{
            lsfgInstance, opts.width, opts.height, opts.flow, opts.performance
        };

        const auto fds{ctx.exportFds()};
        const auto [source, sourceMemory] = importImage(
            dld, *device, physdev, opts.width, opts.height,
            vk::Format::eR8G8B8A8Unorm, 2, fds.sourceFd
        );
        const auto [destination, destinationMemory] = importImage(
            dld, *device, physdev, opts.width, opts.height,
            vk::Format::eR8G8B8A8Unorm, 1, fds.destinationFd
        );
        transitionToGeneral(*device, dld, *source, 2);
        transitionToGeneral(*device, dld, *destination, 1);

        // Import lsfg's timeline semaphore so each generated frame can be
        // read back before the next one overwrites the destination image.
        auto semaphore{vkhelper::createSemaphore(dld, *device, true, true)};
        vkhelper::importSemaphoreFd(dld, *device, *semaphore, fds.syncFd);
        uint64_t timelineValue{1};

        const size_t frameBytes{static_cast<size_t>(opts.width) * opts.height * 4};
        std::vector<uint8_t> input(frameBytes);
        std::vector<uint8_t> output(frameBytes);
        const uint32_t generated{opts.multiplier - 1};

        uint64_t frameIndex{0};
        const auto start{std::chrono::steady_clock::now()};

        bool useBigPipes{opts.bigPipes};
        if (useBigPipes) {
            // Low-RAM guard: skip if less than 256 MB available.
            bool lowRam{false};
            if (std::ifstream mem{"/proc/meminfo"}) {
                std::string key;
                long kb{0};
                while (mem >> key) {
                    if (key == "MemAvailable:") {
                        mem >> kb;
                        lowRam = kb < 256 * 1024;
                        break;
                    }
                    std::string rest;
                    std::getline(mem, rest);
                }
            }
            if (lowRam) {
                std::cerr << "[bridge] low RAM — skipping large pipe buffers\n";
                useBigPipes = false;
            }
        }
        if (useBigPipes) {
            // Ask the kernel for the largest pipe buffers it allows. Unprivileged
            // users are typically capped at /proc/sys/fs/pipe-max-size (1 MiB).
            constexpr int sizes[] = {8 * 1024 * 1024, 4 * 1024 * 1024,
                                     2 * 1024 * 1024, 1024 * 1024};
            for (int fd : {STDIN_FILENO, STDOUT_FILENO}) {
                for (int size : sizes) {
                    if (::fcntl(fd, F_SETPIPE_SZ, size) >= 0) break;
                }
            }
            const int inSize{::fcntl(STDIN_FILENO, F_GETPIPE_SZ)};
            const int outSize{::fcntl(STDOUT_FILENO, F_GETPIPE_SZ)};
            std::cerr << "[bridge] pipe buffers: in "
                      << (inSize > 0 ? inSize / 1024 : 0) << " KB, out "
                      << (outSize > 0 ? outSize / 1024 : 0) << " KB\n";
        }

        using Clock = std::chrono::steady_clock;
        using Ms = std::chrono::duration<double, std::milli>;
        double readMs{0}, uploadMs{0}, generateMs{0}, readbackMs{0}, writeMs{0};
        const auto measure = [](const auto& fn, double& total) {
            const auto t0{Clock::now()};
            fn();
            total += std::chrono::duration_cast<Ms>(Clock::now() - t0).count();
        };

        const bool shmMode{!opts.shmIn.empty()};
        const bool shmOutput{shmMode && !opts.shmOut.empty()};
        std::unique_ptr<SharedReader> reader;
        std::unique_ptr<SharedWriter> writer;
        if (shmMode) {
            if (opts.frameCount == 0) fail("--frame-count required with --shm-in");
            reader = std::make_unique<SharedReader>(opts.shmIn);
            if (shmOutput) {
                writer = std::make_unique<SharedWriter>(
                    opts.shmOut, opts.frameCount * opts.multiplier * frameBytes);
                std::cerr << "[bridge] Shared-memory input + output enabled\n";
            } else {
                std::cerr << "[bridge] Shared-memory input enabled (output streams)\n";
            }
        }

        const auto emit = [&](const std::vector<uint8_t>& frame) {
            if (writer) writer->write(frame);
            else writeAll(STDOUT_FILENO, frame);
        };
        const auto nextFrame = [&]() -> bool {
            if (reader) {
                if (frameIndex >= opts.frameCount) return false;
                const uint8_t* src{reader->frame(frameIndex + opts.frameOffset, frameBytes)};
                std::memcpy(input.data(), src, frameBytes);
                return true;
            }
            return readExact(STDIN_FILENO, input, frameBytes);
        };

        auto lastEnd{Clock::now()};
        while (nextFrame()) {
            // Time spent in the blocking stdin read since the last iteration.
            if (!reader)
                readMs += std::chrono::duration_cast<Ms>(Clock::now() - lastEnd).count();
            measure([&] {
                uploadFrame(*device, dld, *source, opts.width, opts.height,
                            static_cast<uint32_t>(frameIndex % 2), input);
            }, uploadMs);

            for (uint32_t j = 0; j < generated; j++) {
                measure([&] {
                    // Signal the external semaphore so lsfg can start this frame.
                    const vk::SemaphoreSignalInfo signalInfo{
                        .semaphore = *semaphore,
                        .value = timelineValue++
                    };
                    device->signalSemaphore(signalInfo, dld);

                    if (j == 0) {
                        ctx.dispatch(generated);
                    }
                    ctx.acquire();

                    // lsfg signals the next value when the frame is ready.
                    const vk::SemaphoreWaitInfo waitInfo{
                        .semaphoreCount = 1,
                        .pSemaphores = &*semaphore,
                        .pValues = &timelineValue
                    };
                    const auto waitResult{
                        device->waitSemaphores(waitInfo, UINT64_MAX, dld)
                    };
                    if (waitResult != vk::Result::eSuccess) {
                        fail("Timeline semaphore wait failed");
                    }
                    timelineValue++;
                }, generateMs);

                if (frameIndex > 0) {
                    measure([&] {
                        readbackFrame(*device, dld, *destination,
                                      opts.width, opts.height, output);
                    }, readbackMs);
                    measure([&] { emit(output); }, writeMs);
                } else {
                    // No previous frame exists yet — hold the first frame so
                    // output length stays exactly N * multiplier frames.
                    measure([&] { emit(input); }, writeMs);
                }
            }
            measure([&] { emit(input); }, writeMs);
            lastEnd = Clock::now();

            frameIndex++;
            if (frameIndex % 30 == 0) {
                const double secs{std::chrono::duration<double>(
                    std::chrono::steady_clock::now() - start).count()};
                std::cerr << "[bridge] " << frameIndex << " frames, "
                          << (frameIndex / secs) << " fps\n"
                          << "[timing] read " << (readMs / frameIndex) << "ms"
                          << " | upload " << (uploadMs / frameIndex) << "ms"
                          << " | generate " << (generateMs / frameIndex) << "ms"
                          << " | readback " << (readbackMs / frameIndex) << "ms"
                          << " | write " << (writeMs / frameIndex) << "ms\n";
            }
        }

        ctx.idle();
        const double secs{std::chrono::duration<double>(
            std::chrono::steady_clock::now() - start).count()};
        const uint64_t written{frameIndex * opts.multiplier};
        std::cerr << "[bridge] Done: " << frameIndex << " input frames, "
                  << written << " output frames in " << secs << "s\n";
        return EXIT_SUCCESS;
    } catch (const std::exception& e) {
        std::cerr << "[bridge] Error: " << e.what() << "\n";
        const std::string message{e.what()};
        if (message.find("DLL") != std::string::npos ||
            message.find("shader") != std::string::npos) {
            std::cerr << "[bridge] Your lsfg-vk.dll is incompatible or corrupt.\n"
                      << "[bridge] Install the latest Lossless Scaling from Steam\n"
                      << "[bridge] and point --dll at its lsfg-vk.dll.\n";
        }
        return EXIT_FAILURE;
    }
}

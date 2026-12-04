// Windows bridge using the lsfg-vk Windows fork backend directly. The fork
// drives generation on its own Vulkan device and exchanges images through
// Win32 handles, which avoids the broken cross-device external-memory path.
//
// Pipelined: a reader thread prefetches input frames, the GPU stage runs on
// this thread, and a writer thread drains outputs in order. Output bytes and
// ordering are identical to the previous serial version. Per-frame readback
// uses a Vulkan fence instead of a full DeviceWaitIdle.

#include "lsfg-vk-backend/lsfgvk.hpp"
#include "lsfg-vk-common/vulkan/vulkan.hpp"
#include "lsfg-vk-common/vulkan/buffer.hpp"
#include "lsfg-vk-common/vulkan/command_buffer.hpp"
#include "lsfg-vk-common/vulkan/image.hpp"
#include "lsfg-vk-common/vulkan/timeline_semaphore.hpp"
#include "lsfg-vk-common/vulkan/fence.hpp"

#include <algorithm>
#include <array>
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <exception>
#include <cstdio>
#include <cstring>
#include <deque>
#include <filesystem>
#include <iostream>
#include <memory>
#include <mutex>
#include <optional>
#include <stdexcept>
#include <string>
#include <thread>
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

// Read a whole frame; returns false at clean EOF or a truncated tail.
bool readExact(uint8_t* data, size_t size) {
    size_t done{0};
    while (done < size) {
        const size_t n{std::fread(data + done, 1, size - done, stdin)};
        if (n == 0) return false;
        done += n;
    }
    return true;
}

void writeAll(const uint8_t* data, size_t size) {
    size_t done{0};
    while (done < size) {
        const size_t n{std::fwrite(data + done, 1, size - done, stdout)};
        if (n == 0) fail("Failed to write frame to stdout");
        done += n;
    }
}

// Bounded blocking queue for pipelining between threads.
template <typename T>
class BoundedQueue {
public:
    explicit BoundedQueue(size_t capacity) : cap(capacity) {}

    void push(T item) {
        std::unique_lock<std::mutex> lock(m);
        notFull.wait(lock, [&] { return q.size() < cap || closedFlag; });
        if (closedFlag) return;
        q.push_back(std::move(item));
        lock.unlock();
        notEmpty.notify_one();
    }

    bool pop(T& out) {
        std::unique_lock<std::mutex> lock(m);
        notEmpty.wait(lock, [&] { return !q.empty() || closedFlag; });
        if (q.empty()) return false; // closed and drained
        out = std::move(q.front());
        q.pop_front();
        lock.unlock();
        notFull.notify_one();
        return true;
    }

    void close() {
        std::lock_guard<std::mutex> lock(m);
        closedFlag = true;
        notEmpty.notify_all();
        notFull.notify_all();
    }

private:
    size_t cap;
    std::deque<T> q;
    std::mutex m;
    std::condition_variable notEmpty;
    std::condition_variable notFull;
    bool closedFlag{false};
};

using Frame = std::vector<uint8_t>;
using FramePtr = std::shared_ptr<Frame>;

} // namespace

int main(int argc, char** argv) {
    _setmode(_fileno(stdin), _O_BINARY);
    _setmode(_fileno(stdout), _O_BINARY);
    // Large stdio buffers: fewer, bigger syscalls on the pipes.
    static std::vector<char> inBuf(1u << 20);
    static std::vector<char> outBuf(1u << 20);
    setvbuf(stdin, inBuf.data(), _IOFBF, inBuf.size());
    setvbuf(stdout, outBuf.data(), _IOFBF, outBuf.size());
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

        // ---- pipeline queues ----
        BoundedQueue<FramePtr> inQ{4};
        BoundedQueue<FramePtr> outQ{8};

        uint64_t value{1};
        uint64_t frameIndex{0};
        const auto started{std::chrono::steady_clock::now()};
        std::atomic<double> readMs{0}, writeMs{0};
        double uploadMs{0}, generateMs{0}, readbackMs{0};
        using Clock = std::chrono::steady_clock;
        using Ms = std::chrono::duration<double, std::milli>;
        auto measure = [](const auto& fn, double& total) {
            const auto t0{Clock::now()};
            fn();
            total += std::chrono::duration_cast<Ms>(Clock::now() - t0).count();
        };

        std::exception_ptr readerErr{nullptr}, writerErr{nullptr};

        // ---- reader thread: prefetch input frames ----
        std::thread reader([&] {
            try {
                Frame buf(frameBytes);
                while (true) {
                    const auto r0{Clock::now()};
                    const bool ok{readExact(buf.data(), buf.size())};
                    readMs.fetch_add(std::chrono::duration_cast<Ms>(Clock::now() - r0).count());
                    if (!ok) break;
                    inQ.push(std::make_shared<Frame>(buf));
                }
            } catch (...) {
                readerErr = std::current_exception();
            }
            inQ.close();
        });

        // ---- writer thread: emit outputs in order ----
        std::thread writer([&] {
            try {
                FramePtr frame;
                while (outQ.pop(frame)) {
                    const auto w0{Clock::now()};
                    writeAll(frame->data(), frame->size());
                    writeMs.fetch_add(std::chrono::duration_cast<Ms>(Clock::now() - w0).count());
                }
                std::fflush(stdout);
            } catch (...) {
                writerErr = std::current_exception();
            }
        });

        // ---- GPU stage on this thread ----
        std::exception_ptr gpuErr{nullptr};
        try {
        FramePtr input;
        while (inQ.pop(input)) {
            vk::Image& dstImage{frameIndex % 2 == 0 ? frame0 : frame1};
            uint8_t* dstPtr{uploadPtrs[frameIndex % 2]};
            const FramePtr cur = input;
            measure([&] {
                std::memcpy(dstPtr, cur->data(), frameBytes);
                vk::CommandBuffer upload{vk};
                upload.begin(vk);
                upload.copyBufferToImage(vk, uploadBuffers[frameIndex % 2], dstImage);
                upload.end(vk);
                upload.submit(vk);
            }, uploadMs);

            measure([&] {
                sync.signal(vk, value++);
                backend.scheduleFrames(ctx);
            }, generateMs);

            const bool first{frameIndex == 0};
            for (uint32_t i = 0; i < generated; ++i) {
                measure([&] {
                    if (!sync.wait(vk, value++)) fail("timeline semaphore wait failed");
                }, generateMs);
                if (first) continue; // hold the first frame like the Linux bridge
                auto out = std::make_shared<Frame>(frameBytes);
                measure([&] {
                    vk::CommandBuffer read{vk};
                    read.begin(vk);
                    read.copyImageToBuffer(vk, destImages[i], readBuffers[i]);
                    read.end(vk);
                    // submit(vk) already waits on a per-frame fence; no
                    // full-device DeviceWaitIdle needed before reading back.
                    read.submit(vk);
                    std::memcpy(out->data(), readPtrs[i], frameBytes);
                }, readbackMs);
                outQ.push(std::move(out));
            }
            // Keep the first frame twice so output length stays N * multiplier.
            outQ.push(std::make_shared<Frame>(*cur));
            if (frameIndex == 0) outQ.push(std::make_shared<Frame>(*cur));

            ++frameIndex;
            if (frameIndex % 30 == 0) {
                const double secs{std::chrono::duration<double>(
                    Clock::now() - started).count()};
                std::cerr << "[bridge] " << frameIndex << " frames, "
                          << (frameIndex / secs) << " fps\n"
                          << "[timing] read " << (readMs.load() / frameIndex) << "ms"
                          << " | upload " << (uploadMs / frameIndex) << "ms"
                          << " | generate " << (generateMs / frameIndex) << "ms"
                          << " | readback " << (readbackMs / frameIndex) << "ms"
                          << " | write " << (writeMs.load() / frameIndex) << "ms\n";
            }
        }

        } // end GPU try
        catch (...) { gpuErr = std::current_exception(); }

        inQ.close();
        outQ.close();
        if (reader.joinable()) reader.join();
        if (writer.joinable()) writer.join();

        if (gpuErr) std::rethrow_exception(gpuErr);
        if (readerErr) std::rethrow_exception(readerErr);
        if (writerErr) std::rethrow_exception(writerErr);

        backend.closeContext(ctx);
        std::cerr << "[bridge] Done: " << frameIndex << " input frames, "
                  << frameIndex * opts.multiplier << " output frames\n";
        return EXIT_SUCCESS;
    } catch (const std::exception& e) {
        std::cerr << "[bridge] Error: " << e.what() << "\n";
        return EXIT_FAILURE;
    }
}

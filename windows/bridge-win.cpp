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
#include <cstdlib>
#include <cstring>
#include <deque>
#include <filesystem>
#include <iomanip>
#include <iostream>
#include <memory>
#include <sstream>
#include <mutex>
#include <optional>
#include <stdexcept>
#include <system_error>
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
    bool sceneDetect{false};
    bool advancedLog{false};
    // Raw-file transport: mirrors the Linux bridge's --shm-in/--shm-out.
    // These are ordinary preallocated raw files, not mmap'd memory.
    std::string shmIn;
    std::string shmOut;
    uint64_t frameCount{0};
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
        else if (arg == "--model") {
            const std::string model{value("--model")};
            if (model == "4.0") {
                // The fork backend reads shader chains from Lossless.dll and
                // has no LSFG 4 pipeline yet.
                std::cerr << "[bridge] Model 4.0 requested, but the Windows "
                             "backend only supports 3.1; using 3.1\n";
            }
        }
        else if (arg == "--bit-depth") {
            const std::string depth{value("--bit-depth")};
            if (depth != "8")
                std::cerr << "[bridge] --bit-depth " << depth
                          << " needs LSFG 4.0; the Windows backend "
                             "only supports 8-bit 3.1, ignoring\n";
        }
        else if (arg == "--color-space") { (void)value("--color-space"); }
        else if (arg == "--transfer-function") { (void)value("--transfer-function"); }
        else if (arg == "--performance") opts.perf = true;
        else if (arg == "--no-performance") opts.perf = false;
        else if (arg == "--fp16") opts.fp16 = true;
        else if (arg == "--no-fp16") opts.fp16 = false;
        else if (arg == "--scene-detect") opts.sceneDetect = true;
        else if (arg == "--advanced-log") opts.advancedLog = true;
        else if (arg == "--big-pipes") { /* Linux-only; ignore on Windows. */ }
        else if (arg == "--shm-in") opts.shmIn = value("--shm-in");
        else if (arg == "--shm-out") opts.shmOut = value("--shm-out");
        else if (arg == "--frame-count") opts.frameCount = std::stoull(value("--frame-count"));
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
    if (!opts.shmIn.empty() && opts.frameCount == 0)
        fail("--frame-count required with --shm-in");
    return opts;
}

// Read a whole frame; returns false at clean EOF or a truncated tail.
bool readExact(FILE* stream, uint8_t* data, size_t size) {
    size_t done{0};
    while (done < size) {
        const size_t n{std::fread(data + done, 1, size - done, stream)};
        if (n == 0) return false;
        done += n;
    }
    return true;
}

void writeAll(FILE* stream, const uint8_t* data, size_t size) {
    size_t done{0};
    while (done < size) {
        const size_t n{std::fwrite(data + done, 1, size - done, stream)};
        if (n == 0) fail("Failed to write frame to output");
        done += n;
    }
}

// Sparse luminance sample used for cheap scene-cut detection.
void sampleLuma(const uint8_t* pixels, uint32_t width, uint32_t height,
                std::vector<uint8_t>& samples) {
    constexpr uint32_t stride{8};
    size_t index{0};
    for (uint32_t y{0}; y < height; y += stride) {
        for (uint32_t x{0}; x < width; x += stride) {
            const uint8_t* p{pixels + (static_cast<size_t>(y) * width + x) * 4};
            samples.at(index++) = static_cast<uint8_t>((p[0] * 77 + p[1] * 150 + p[2] * 29) >> 8);
        }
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
    // Lightweight capability probe used by the GUI's Vulkan status row.
    for (int i{1}; i < argc; ++i) {
        if (std::string(argv[i]) != "--vulkan-check") continue;
        std::string probeGpu;
        for (int j{1}; j + 1 < argc; ++j) {
            if (std::string(argv[j]) == "--gpu") probeGpu = argv[j + 1];
        }
        try {
            const vk::Vulkan probe{
                "lsfg-vfi", vk::version{1, 0, 0},
                "lsfg-vfi", vk::version{1, 0, 0},
                [&probeGpu](const vk::VulkanInstanceFuncs fi,
                            const std::vector<VkPhysicalDevice>& devices) {
                    if (probeGpu.empty()) return devices.front();
                    for (const auto& dev : devices) {
                        VkPhysicalDeviceProperties2 props{
                            .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2};
                        fi.GetPhysicalDeviceProperties2(dev, &props);
                        if (probeGpu == props.properties.deviceName) return dev;
                    }
                    return devices.front();
                }
            };
            VkPhysicalDeviceProperties2 props{
                .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2};
            probe.fi().GetPhysicalDeviceProperties2(probe.physdev(), &props);
            const auto api{props.properties.apiVersion};
            std::cout << "[bridge] vulkan-api=" << VK_VERSION_MAJOR(api) << "."
                      << VK_VERSION_MINOR(api) << "." << VK_VERSION_PATCH(api)
                      << " host-copy=" << (probe.supportsHostImageCopy() ? 1 : 0) << "\n";
        } catch (const std::exception& e) {
            std::cout << "[bridge] vulkan-api=unknown host-copy=0 (" << e.what() << ")\n";
        }
        return EXIT_SUCCESS;
    }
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

        const int hcMode{vk.hostImageCopyMode()}; // 0 none, 1 core 1.4, 2 EXT
        const bool hostCopy{hcMode != 0};
        if (opts.advancedLog) {
            std::cerr << "[bridge] host-image-copy: "
                      << (hcMode == 1 ? "direct (Vulkan 1.4)"
                         : hcMode == 2 ? "direct (VK_EXT_host_image_copy)"
                                       : "staging-buffer fallback") << "\n";
        }

        HANDLE source0{}, source1{};
        const VkImageUsageFlags srcUsage{VK_IMAGE_USAGE_TRANSFER_DST_BIT |
            VK_IMAGE_USAGE_SAMPLED_BIT |
            (hostCopy ? VK_IMAGE_USAGE_HOST_TRANSFER_BIT : 0)};
        if (opts.advancedLog) std::cerr << "[bridge] creating source images\n";
        vk::Image frame0{vk, extent, VK_FORMAT_R8G8B8A8_UNORM,
            srcUsage, std::nullopt, &source0};
        vk::Image frame1{vk, extent, VK_FORMAT_R8G8B8A8_UNORM,
            srcUsage, std::nullopt, &source1};

        const uint32_t generated{opts.multiplier - 1};
        const VkImageUsageFlags dstUsage{VK_IMAGE_USAGE_TRANSFER_SRC_BIT |
            VK_IMAGE_USAGE_SAMPLED_BIT |
            (hostCopy ? VK_IMAGE_USAGE_HOST_TRANSFER_BIT : 0)};
        if (opts.advancedLog) std::cerr << "[bridge] creating " << generated << " destination images\n";
        std::vector<vk::Image> destImages;
        std::vector<HANDLE> destHandles;
        for (uint32_t i = 0; i < generated; ++i) {
            HANDLE handle{};
            destImages.emplace_back(vk, extent, VK_FORMAT_R8G8B8A8_UNORM,
                dstUsage, std::nullopt, &handle);
            destHandles.push_back(handle);
        }

        if (hostCopy) {
            // Host copies require a defined layout; move all images to GENERAL.
            std::vector<VkImageMemoryBarrier> barriers;
            auto addBarrier = [&](const vk::Image& image) {
                barriers.push_back(VkImageMemoryBarrier{
                    .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                    .srcAccessMask = VK_ACCESS_NONE,
                    .dstAccessMask = VK_ACCESS_MEMORY_WRITE_BIT,
                    .oldLayout = VK_IMAGE_LAYOUT_UNDEFINED,
                    .newLayout = VK_IMAGE_LAYOUT_GENERAL,
                    .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                    .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                    .image = image.handle(),
                    .subresourceRange = {
                        .aspectMask = VK_IMAGE_ASPECT_COLOR_BIT,
                        .levelCount = 1, .layerCount = 1}
                });
            };
            addBarrier(frame0);
            addBarrier(frame1);
            for (const auto& image : destImages) addBarrier(image);
            vk::CommandBuffer init{vk};
            init.begin(vk);
            init.insertBarriers(vk, barriers);
            init.end(vk);
            init.submit(vk);
        }

        if (opts.advancedLog) std::cerr << "[bridge] creating timeline semaphore\n";
        HANDLE syncHandle{};
        vk::TimelineSemaphore sync{vk, 0, std::nullopt, &syncHandle};

        if (opts.advancedLog) {
            std::cerr << "[bridge] Windows fork backend init " << opts.width << "x" << opts.height
                      << " flow=" << opts.flow << " x" << opts.multiplier << "\n";
        }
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
            FILE* inFile{nullptr};
            try {
                if (!opts.shmIn.empty()) {
                    inFile = std::fopen(opts.shmIn.c_str(), "rb");
                    if (!inFile) fail("Cannot open shared input file: " + opts.shmIn);
                }
                FILE* const src{inFile ? inFile : stdin};
                Frame buf(frameBytes);
                uint64_t readCount{0};
                while (true) {
                    if (inFile && readCount >= opts.frameCount) break;
                    const auto r0{Clock::now()};
                    bool ok{false};
                    if (inFile) {
                        // FFmpeg truncates then grows the shared input file.
                        // Read sequentially and retry short reads after a sleep —
                        // avoids re-opening/statting the file every 2ms while
                        // the decoder is writing it (heavy contention).
                        size_t done{0};
                        auto lastProgress{Clock::now()};
                        while (done < buf.size()) {
                            const size_t n{std::fread(buf.data() + done, 1,
                                                      buf.size() - done, src)};
                            if (n > 0) {
                                done += n;
                                lastProgress = Clock::now();
                            } else {
                                if (Clock::now() - lastProgress > std::chrono::seconds(30))
                                    fail("Decoder stopped before writing all frames (expected "
                                         + std::to_string(readCount + 1) + ")");
                                std::this_thread::sleep_for(std::chrono::milliseconds(2));
                            }
                        }
                        ok = true;
                    } else {
                        ok = readExact(src, buf.data(), buf.size());
                    }
                    readMs.fetch_add(std::chrono::duration_cast<Ms>(Clock::now() - r0).count());
                    if (!ok) break;
                    inQ.push(std::make_shared<Frame>(buf));
                    ++readCount;
                }
            } catch (...) {
                readerErr = std::current_exception();
            }
            if (inFile) std::fclose(inFile);
            inQ.close();
        });

        // ---- writer thread: emit outputs in order ----
        std::thread writer([&] {
            FILE* outFile{nullptr};
            FILE* sink{nullptr};
            try {
                if (!opts.shmOut.empty()) {
                    outFile = std::fopen(opts.shmOut.c_str(), "wb");
                    if (!outFile) fail("Cannot create shared output file: " + opts.shmOut);
                }
                sink = outFile ? outFile : stdout;
            } catch (...) {
                writerErr = std::current_exception();
            }
            FramePtr frame;
            // Even after a write failure, keep draining the queue: otherwise
            // the GPU stage blocks on a full outQ and the bridge never exits.
            while (outQ.pop(frame)) {
                if (!sink) continue;
                try {
                    const auto w0{Clock::now()};
                    writeAll(sink, frame->data(), frame->size());
                    writeMs.fetch_add(std::chrono::duration_cast<Ms>(Clock::now() - w0).count());
                } catch (...) {
                    if (!writerErr) writerErr = std::current_exception();
                    sink = nullptr;
                }
            }
            if (sink) std::fflush(sink);
            if (outFile) std::fclose(outFile);
        });

        // ---- GPU stage on this thread ----
        std::exception_ptr gpuErr{nullptr};
        uint32_t sceneCuts{0};
        try {
        const size_t sampleCount{
            (static_cast<size_t>(opts.width) + 7) / 8 *
            ((static_cast<size_t>(opts.height) + 7) / 8)};
        std::vector<uint8_t> prevSamples(sampleCount, 0), curSamples(sampleCount, 0);
        FramePtr input;
        while (inQ.pop(input)) {
            vk::Image& dstImage{frameIndex % 2 == 0 ? frame0 : frame1};
            uint8_t* dstPtr{uploadPtrs[frameIndex % 2]};
            const FramePtr cur = input;

            bool sceneCut{false};
            if (opts.sceneDetect) {
                sampleLuma(cur->data(), opts.width, opts.height, curSamples);
                if (frameIndex > 0) {
                    uint64_t total{0};
                    for (size_t k{0}; k < sampleCount; ++k) {
                        total += static_cast<uint64_t>(std::abs(
                            static_cast<int>(curSamples[k]) - static_cast<int>(prevSamples[k])));
                    }
                    const double meanDifference{static_cast<double>(total) / sampleCount};
                    if (meanDifference >= 45.0) {
                        sceneCut = true;
                        ++sceneCuts;
                        std::cerr << "[bridge] scene cut at frame " << frameIndex
                                  << " (mean luma diff " << meanDifference << ")\n";
                    }
                }
                prevSamples.swap(curSamples);
            }

            measure([&] {
                if (hcMode == 1) {
                    const VkMemoryToImageCopy region{
                        .pHostPointer = cur->data(),
                        .imageSubresource = {
                            .aspectMask = VK_IMAGE_ASPECT_COLOR_BIT,
                            .layerCount = 1},
                        .imageExtent = {opts.width, opts.height, 1}
                    };
                    const VkCopyMemoryToImageInfo info{
                        .dstImage = dstImage.handle(),
                        .dstImageLayout = VK_IMAGE_LAYOUT_GENERAL,
                        .regionCount = 1, .pRegions = &region
                    };
                    vk.df().CopyMemoryToImage(vk.dev(), &info);
                } else if (hcMode == 2) {
                    VkMemoryToImageCopyEXT region{
                        .pHostPointer = cur->data(),
                        .imageSubresource = {
                            .aspectMask = VK_IMAGE_ASPECT_COLOR_BIT,
                            .layerCount = 1},
                        .imageExtent = {opts.width, opts.height, 1}
                    };
                    const VkCopyMemoryToImageInfoEXT info{
                        .dstImage = dstImage.handle(),
                        .dstImageLayout = VK_IMAGE_LAYOUT_GENERAL,
                        .regionCount = 1, .pRegions = &region
                    };
                    vk.df().CopyMemoryToImageEXT(vk.dev(), &info);
                } else {
                    std::memcpy(dstPtr, cur->data(), frameBytes);
                    vk::CommandBuffer upload{vk};
                    upload.begin(vk);
                    upload.copyBufferToImage(vk, uploadBuffers[frameIndex % 2], dstImage);
                    upload.end(vk);
                    upload.submit(vk);
                }
            }, uploadMs);

            measure([&] {
                sync.signal(vk, value++);
                backend.scheduleFrames(ctx);
            }, generateMs);

            const bool first{frameIndex == 0};
            auto passthrough = [&] { return std::make_shared<Frame>(*cur); };
            for (uint32_t i = 0; i < generated; ++i) {
                measure([&] {
                    if (!sync.wait(vk, value++)) fail("timeline semaphore wait failed");
                }, generateMs);
                if (first) continue; // hold the first frame like the Linux bridge
                if (sceneCut) {
                    // Two source frames are unrelated across a cut: don't read
                    // back lsfg's generated frame; hold the current frame.
                    outQ.push(passthrough());
                    continue;
                }
                auto out = std::make_shared<Frame>(frameBytes);
                measure([&] {
                    if (hcMode == 1) {
                        const VkImageToMemoryCopy region{
                            .pHostPointer = out->data(),
                            .imageSubresource = {
                                .aspectMask = VK_IMAGE_ASPECT_COLOR_BIT,
                                .layerCount = 1},
                            .imageExtent = {opts.width, opts.height, 1}
                        };
                        const VkCopyImageToMemoryInfo info{
                            .srcImage = destImages[i].handle(),
                            .srcImageLayout = VK_IMAGE_LAYOUT_GENERAL,
                            .regionCount = 1, .pRegions = &region
                        };
                        vk.df().CopyImageToMemory(vk.dev(), &info);
                    } else if (hcMode == 2) {
                        VkImageToMemoryCopyEXT region{
                            .pHostPointer = out->data(),
                            .imageSubresource = {
                                .aspectMask = VK_IMAGE_ASPECT_COLOR_BIT,
                                .layerCount = 1},
                            .imageExtent = {opts.width, opts.height, 1}
                        };
                        const VkCopyImageToMemoryInfoEXT info{
                            .srcImage = destImages[i].handle(),
                            .srcImageLayout = VK_IMAGE_LAYOUT_GENERAL,
                            .regionCount = 1, .pRegions = &region
                        };
                        vk.df().CopyImageToMemoryEXT(vk.dev(), &info);
                    } else {
                        vk::CommandBuffer read{vk};
                        read.begin(vk);
                        read.copyImageToBuffer(vk, destImages[i], readBuffers[i]);
                        read.end(vk);
                        // submit(vk) already waits on a per-frame fence; no
                        // full-device DeviceWaitIdle needed before reading back.
                        read.submit(vk);
                        std::memcpy(out->data(), readPtrs[i], frameBytes);
                    }
                }, readbackMs);
                outQ.push(std::move(out));
            }
            // Keep the current frame for output-length parity.
            outQ.push(passthrough());
            if (frameIndex == 0) outQ.push(passthrough());

            ++frameIndex;
            if (frameIndex % 30 == 0) {
                const double secs{std::chrono::duration<double>(
                    Clock::now() - started).count()};
                // Rounded numbers normally; full precision with --advanced-log.
                const auto fmtNum = [](double v, int decimals) -> std::string {
                    std::ostringstream oss;
                    if (decimals >= 0) oss << std::fixed << std::setprecision(decimals);
                    oss << v;
                    return oss.str();
                };
                const int fpsDecimals = opts.advancedLog ? -1 : 0;
                const int msDecimals = opts.advancedLog ? -1 : 2;
                std::cerr << "[bridge] " << frameIndex << " frames, "
                          << fmtNum(frameIndex / secs, fpsDecimals) << " fps\n"
                          << "[timing] read " << fmtNum(readMs.load() / frameIndex, msDecimals) << "ms"
                          << " | upload " << fmtNum(uploadMs / frameIndex, msDecimals) << "ms"
                          << " | generate " << fmtNum(generateMs / frameIndex, msDecimals) << "ms"
                          << " | readback " << fmtNum(readbackMs / frameIndex, msDecimals) << "ms"
                          << " | write " << fmtNum(writeMs.load() / frameIndex, msDecimals) << "ms\n";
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
        if (opts.sceneDetect)
            std::cerr << "[bridge] scene cuts held: " << sceneCuts << "\n";
        return EXIT_SUCCESS;
    } catch (const std::exception& e) {
        std::cerr << "[bridge] Error: " << e.what() << "\n";
        return EXIT_FAILURE;
    }
}

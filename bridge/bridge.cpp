// lsfg-vfi bridge — feeds raw RGBA frames through lsfg-vk frame generation.
// Original code (GPL-3.0-or-later). Calls the user-installed lsfg-vk pipeline library.
// No lsfg-vk source is contained in this repository.

#include <lsfg-vk/lsfgvk.hpp>
#include <vk>

#ifdef _WIN32
#include <windows.h>
#endif

#include <algorithm>
#include <array>
#include <chrono>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <filesystem>
#include <fstream>
#include <iomanip>
#include <iostream>
#include <sstream>
#include <memory>
#include <optional>
#include <stdexcept>
#include <string>
#include <string_view>
#include <thread>
#include <type_traits>
#include <utility>
#include <vector>

#ifdef _WIN32
#include <windows.h>
#include <fcntl.h>
#include <io.h>
#include <sys/types.h>
// Anonymous pipes use CRT file descriptors on Windows (MinGW already
// defines STDIN_FILENO / STDOUT_FILENO as 0 / 1).
#define write  _write
#define read   _read
#define close  _close
#define open   _open
#define ftruncate _chsize_s
#else
#include <fcntl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>
#endif

#ifndef F_SETPIPE_SZ
#define F_SETPIPE_SZ 1031
#endif
#ifndef F_GETPIPE_SZ
#define F_GETPIPE_SZ 1032
#endif

#include "lsfg-vk-helper/vkhelper.hpp"

namespace {

// lsfg-vk 2.0 removed Context::readback(); keep the older call when available
// and fall back to our own image readback otherwise.
template <typename T, typename = void>
struct has_readback : std::false_type {};
template <typename T>
struct has_readback<T, std::void_t<decltype(
    std::declval<T&>().readback(std::declval<std::vector<uint8_t>&>()))>>
    : std::true_type {};

struct Options {
    std::string dll;
    std::string gpu;
    bool bigPipes{false};
    std::string shmIn;
    std::string shmOut;
    uint64_t frameCount = 0;
    uint32_t width = 0;
    uint32_t height = 0;
    float flow = 0.5F;
    uint32_t multiplier = 2;
    std::string model = "3.1";
    std::string bitDepth = "8";
    std::string colorSpace = "srgb";
    std::string transferFunction = "srgb";
    bool performance = true;
    bool fp16 = false;
    bool sceneDetect = false;
    bool advancedLog = false;
};

[[noreturn]] void fail(const std::string& message) {
    throw std::runtime_error(message);
}

struct ColorFormat {
    lsfgvk::BitDepth depth;
    vk::Format format;
    size_t bytesPerPixel;
};

ColorFormat parseBitDepth(const std::string& value) {
    if (value == "8") {
        return {lsfgvk::BitDepth::R8G8B8A8, vk::Format::eR8G8B8A8Unorm, 4};
    }
    if (value == "10") {
        // A2B10G10R10 is a packed 32-bit pixel: still 4 bytes per pixel.
        return {lsfgvk::BitDepth::A2B10G10R10,
                vk::Format::eA2B10G10R10UnormPack32, 4};
    }
    if (value == "16") {
        // R16G16B16A16 SFLOAT: 8 bytes per pixel.
        return {lsfgvk::BitDepth::R16G16B16A16,
                vk::Format::eR16G16B16A16Sfloat, 8};
    }
    fail("--bit-depth must be 8, 10 or 16 (got '" + value + "')");
}

lsfgvk::ColorSpace parseColorSpace(const std::string& value) {
    if (value == "srgb") return lsfgvk::ColorSpace::SRGB;
    if (value == "hdr10") return lsfgvk::ColorSpace::HDR10;
    if (value == "scrgb") return lsfgvk::ColorSpace::SCRGB;
    if (value == "dcip3") return lsfgvk::ColorSpace::DCIP3;
    fail("--color-space must be srgb, hdr10, scrgb or dcip3 (got '" + value + "')");
}

lsfgvk::TransferFunction parseTransferFunction(const std::string& value) {
    if (value == "srgb") return lsfgvk::TransferFunction::SRGB;
    if (value == "linear") return lsfgvk::TransferFunction::LINEAR;
    if (value == "hdr10-pq") return lsfgvk::TransferFunction::HDR10_PQ;
    if (value == "hdr10-hlg") return lsfgvk::TransferFunction::HDR10_HLG;
    if (value == "scrgbnl") return lsfgvk::TransferFunction::SCRGBNL;
    if (value == "dcip3") return lsfgvk::TransferFunction::DCIP3;
    fail("--transfer-function must be srgb, linear, hdr10-pq, hdr10-hlg, "
         "scrgbnl or dcip3 (got '" + value + "')");
}

// Sparse luminance sample used for cheap scene-cut detection in the bridge.
void sampleLuma(const std::vector<uint8_t>& pixels, uint32_t width, uint32_t height,
                std::vector<uint8_t>& samples) {
    constexpr uint32_t stride{8};
    size_t index{0};
    for (uint32_t y{0}; y < height; y += stride) {
        for (uint32_t x{0}; x < width; x += stride) {
            const uint8_t* p{pixels.data() + (static_cast<size_t>(y) * width + x) * 4};
            samples.at(index++) = static_cast<uint8_t>((p[0] * 77 + p[1] * 150 + p[2] * 29) >> 8);
        }
    }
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
        else if (arg == "--width") opts.width = static_cast<uint32_t>(std::stoul(needsValue("--width")));
        else if (arg == "--height") opts.height = static_cast<uint32_t>(std::stoul(needsValue("--height")));
        else if (arg == "--flow") opts.flow = std::stof(needsValue("--flow"));
        else if (arg == "--multiplier") opts.multiplier = static_cast<uint32_t>(std::stoul(needsValue("--multiplier")));
        else if (arg == "--model") opts.model = needsValue("--model");
        else if (arg == "--bit-depth") opts.bitDepth = needsValue("--bit-depth");
        else if (arg == "--color-space") opts.colorSpace = needsValue("--color-space");
        else if (arg == "--transfer-function") opts.transferFunction = needsValue("--transfer-function");
        else if (arg == "--performance") opts.performance = true;
        else if (arg == "--no-performance") opts.performance = false;
        else if (arg == "--fp16") opts.fp16 = true;
        else if (arg == "--no-fp16") opts.fp16 = false;
        else if (arg == "--scene-detect") opts.sceneDetect = true;
        else if (arg == "--advanced-log") opts.advancedLog = true;
        else if (arg == "--help" || arg == "-h") {
            std::cout << "Usage: bridge --dll PATH --width W --height H [options]\n"
                      << "  --gpu NAME           Vulkan device name/PCI id\n"
                      << "  --flow FLOAT         Flow scale 0.25-1.0 (default 0.5)\n"
                      << "  --multiplier INT     Output frames per input (default 2)\n"
                      << "  --model VERSION      LSFG model: 3.1 (default) or 4.0\n"
                      << "  --bit-depth N        8 (default), 10 or 16 (LSFG 4.0 color)\n"
                      << "  --color-space NAME   srgb (default), hdr10, scrgb or dcip3\n"
                      << "  --transfer-function NAME  srgb (default), linear, hdr10-pq,\n"
                      << "                       hdr10-hlg, scrgbnl or dcip3\n"
                      << "  --performance        Performance mode (default on; not available in 4.0)\n"
                      << "  --no-performance     Disable performance mode\n"
                      << "  --fp16 / --no-fp16   FP16 shaders (default off)\n"
                      << "  --scene-detect       Hold frames across scene cuts (no ghosting)\n"
                      << "  --advanced-log       Full-precision fps/timing numbers in logs\n";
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

static bool gHostImageCopy{false};

vk::UniqueDevice createDevice(
    vk::detail::DispatchLoaderDynamic& dld,
    const vk::PhysicalDevice& physdev,
    bool advancedLog
) {
#ifdef _WIN32
    constexpr std::array<const char*, 2> wanted{
        vk::KHRExternalMemoryWin32ExtensionName,
        vk::KHRExternalSemaphoreWin32ExtensionName
    };
#else
    constexpr std::array<const char*, 2> wanted{
        vk::KHRExternalMemoryFdExtensionName,
        vk::KHRExternalSemaphoreFdExtensionName
    };
#endif
    std::vector<const char*> extensions;
    for (const char* name : wanted) {
        const bool present{std::any_of(
            physdev.enumerateDeviceExtensionProperties(nullptr, dld).begin(),
            physdev.enumerateDeviceExtensionProperties(nullptr, dld).end(),
            [name](const vk::ExtensionProperties& p) {
                return std::string(p.extensionName.data()) == name;
            })};
        if (present) extensions.push_back(name);
        else if (advancedLog) std::cerr << "[bridge] missing device extension: " << name << "\n";
    }
    // hostImageCopy is a Vulkan 1.4 feature. Older drivers (e.g. the Windows
    // UHD 620 at 1.3.215) need the staging-buffer fallback instead.
    const auto deviceApiVersion{physdev.getProperties(dld).apiVersion};
    gHostImageCopy = deviceApiVersion >= VK_API_VERSION_1_4;
    if (!gHostImageCopy && advancedLog) {
        std::cerr << "[bridge] Vulkan " << VK_VERSION_MAJOR(deviceApiVersion)
                  << "." << VK_VERSION_MINOR(deviceApiVersion)
                  << " — using staging-buffer image copy\n";
    }
    vk::PhysicalDeviceVulkan14Features vk14Info{
        .hostImageCopy = vk::True,
    };
    vk::PhysicalDeviceVulkan12Features vk12Info{
        .pNext = gHostImageCopy ? static_cast<void*>(&vk14Info) : nullptr,
        .timelineSemaphore = vk::True
    };
    const float queuePriority{1.0F};
    const vk::DeviceQueueCreateInfo queueInfo{
        .queueFamilyIndex = 0,
        .queueCount = 1,
        .pQueuePriorities = &queuePriority
    };
    const std::vector<const char*> noExtensions;
    auto info = [&](void* pNext, const std::vector<const char*>& exts) {
        return vk::DeviceCreateInfo{
            .pNext = pNext,
            .queueCreateInfoCount = 1,
            .pQueueCreateInfos = &queueInfo,
            .enabledExtensionCount = static_cast<uint32_t>(exts.size()),
            .ppEnabledExtensionNames = exts.empty() ? nullptr : exts.data(),
        };
    };
    auto attempt = [&](const char* label, const vk::DeviceCreateInfo& cfg)
        -> std::optional<vk::UniqueDevice> {
        if (advancedLog) {
            std::cerr << "[bridge] trying " << label << " (" << cfg.enabledExtensionCount
                      << " extensions, pNext=" << (cfg.pNext ? "yes" : "no") << ")\n";
        }
        try {
            return physdev.createDeviceUnique(cfg, nullptr, dld);
        } catch (const vk::SystemError& e) {
            if (advancedLog) std::cerr << "[bridge] createDevice " << label << " failed: " << e.what() << "\n";
            return std::nullopt;
        } catch (const std::exception& e) {
            if (advancedLog) std::cerr << "[bridge] createDevice " << label << " failed (std): " << e.what() << "\n";
            return std::nullopt;
        } catch (...) {
            if (advancedLog) std::cerr << "[bridge] createDevice " << label << " failed (unknown)\n";
            return std::nullopt;
        }
    };
    // Prefer the full config; older drivers reject parts of it, so find the
    // richest one they accept and report exactly where the boundary is.
    for (const auto& [label, cfg] : {
             std::pair<const char*, vk::DeviceCreateInfo>{
                 "features+extensions", info(&vk12Info, extensions)},
             {"extensions", info(nullptr, extensions)},
             {"features", info(&vk12Info, noExtensions)},
             {"plain", info(nullptr, noExtensions)},
         }) {
        if (auto device{attempt(label, cfg)}) {
            if (advancedLog) std::cerr << "[bridge] device created with " << label << "\n";
            dld.init(**device);
            return std::move(*device);
        }
    }
    fail("No acceptable Vulkan device configuration");
}

std::pair<vk::UniqueImage, vk::UniqueDeviceMemory> importImage(
    const vk::detail::DispatchLoaderDynamic& dld,
    const vk::Device& device,
    const vk::PhysicalDevice& physdev,
    uint32_t width,
    uint32_t height,
    vk::Format format,
    uint32_t layers,
    vk::ImageUsageFlags usage,
    // lsfg-vk 2.0 removed the ShareHandle alias; FileDescriptors now stores
    // raw int FDs. decltype keeps this compatible with both APIs.
    decltype(lsfgvk::FileDescriptors::sourceFd) fd
) {
    // Usage must match the flags lsfg-vk created its external images
    // with (storage|sampled|transfer), otherwise the memory
    // requirements — reported size/type bits — can differ from the
    // exported allocation, and the FD import allocation fails (this
    // bit us on the R16-SFLOAT format).
    auto image{vkhelper::createImage(
        dld, device, {width, height}, format, layers,
        usage, true
    )};
    const auto requirements{device.getImageMemoryRequirements(*image, dld)};

    const vk::MemoryDedicatedAllocateInfo dedicatedInfo{.image = *image};
#ifdef _WIN32
    const vk::ImportMemoryWin32HandleInfoKHR importInfo{
        .pNext = &dedicatedInfo,
        .handleType = vk::ExternalMemoryHandleTypeFlagBits::eOpaqueWin32,
        .handle = fd
    };
#else
    const vk::ImportMemoryFdInfoKHR importInfo{
        .pNext = &dedicatedInfo,
        .handleType = vk::ExternalMemoryHandleTypeFlagBits::eOpaqueFd,
        .fd = fd
    };
#endif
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

// Vulkan 1.3 fallback for the 1.4 host-image-copy calls above: stage frames
// through a host-visible buffer with ordinary transfer commands.
struct CopyCtx {
    vk::Queue queue;
    vk::UniqueCommandPool pool;
    vk::UniqueCommandBuffer cmd;
    vk::UniqueBuffer buffer;
    vk::UniqueDeviceMemory memory;
    uint8_t* mapped{nullptr};
};

CopyCtx makeCopyCtx(
    const vk::detail::DispatchLoaderDynamic& dld,
    const vk::Device& device,
    const vk::PhysicalDevice& physdev,
    vk::DeviceSize bytes
) {
    CopyCtx c;
    c.queue = device.getQueue(0, 0, dld);
    c.pool = device.createCommandPoolUnique(
        vk::CommandPoolCreateInfo{
            .flags = vk::CommandPoolCreateFlagBits::eTransient,
            .queueFamilyIndex = 0,
        }, nullptr, dld);
    c.cmd = std::move(device.allocateCommandBuffersUnique(
        vk::CommandBufferAllocateInfo{
            .commandPool = *c.pool,
            .level = vk::CommandBufferLevel::ePrimary,
            .commandBufferCount = 1,
        }, dld).front());
    c.buffer = device.createBufferUnique(
        vk::BufferCreateInfo{
            .size = bytes,
            .usage = vk::BufferUsageFlagBits::eTransferSrc
                   | vk::BufferUsageFlagBits::eTransferDst,
        }, nullptr, dld);
    const auto req{device.getBufferMemoryRequirements(*c.buffer, dld)};
    c.memory = vkhelper::allocateMemory(
        dld, device, physdev, req.size, req.memoryTypeBits, true);
    device.bindBufferMemory(*c.buffer, *c.memory, 0, dld);
    c.mapped = static_cast<uint8_t*>(device.mapMemory(*c.memory, 0, bytes, {}, dld));
    if (!c.mapped) fail("Cannot map staging buffer");
    return c;
}

void imageBarrier(
    vk::CommandBuffer cmd,
    const vk::detail::DispatchLoaderDynamic& dld,
    const vk::Image& image,
    uint32_t layers,
    vk::AccessFlags src,
    vk::AccessFlags dst,
    vk::ImageLayout oldLayout,
    vk::ImageLayout newLayout,
    vk::PipelineStageFlags srcStage,
    vk::PipelineStageFlags dstStage
) {
    const vk::ImageMemoryBarrier barrier{
        .srcAccessMask = src,
        .dstAccessMask = dst,
        .oldLayout = oldLayout,
        .newLayout = newLayout,
        .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
        .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
        .image = image,
        .subresourceRange = {
            .aspectMask = vk::ImageAspectFlagBits::eColor,
            .baseMipLevel = 0,
            .levelCount = 1,
            .baseArrayLayer = 0,
            .layerCount = layers,
        },
    };
    cmd.pipelineBarrier(srcStage, dstStage, {}, {}, {}, barrier, dld);
}

void transitionToGeneral13(
    const CopyCtx& c,
    const vk::Device& device,
    const vk::detail::DispatchLoaderDynamic& dld,
    const vk::Image& image,
    uint32_t layers
) {
    (void)device;
    auto cmd{*c.cmd};
    cmd.reset({}, dld);
    cmd.begin(vk::CommandBufferBeginInfo{
        .flags = vk::CommandBufferUsageFlagBits::eOneTimeSubmit}, dld);
    imageBarrier(cmd, dld, image, layers, {},
                 vk::AccessFlagBits::eMemoryRead | vk::AccessFlagBits::eMemoryWrite,
                 vk::ImageLayout::eUndefined, vk::ImageLayout::eGeneral,
                 vk::PipelineStageFlagBits::eTopOfPipe,
                 vk::PipelineStageFlagBits::eAllCommands);
    cmd.end(dld);
    const vk::SubmitInfo submit{.commandBufferCount = 1, .pCommandBuffers = &cmd};
    c.queue.submit(submit, nullptr, dld);
    c.queue.waitIdle(dld);
}

void uploadFrame13(
    const CopyCtx& c,
    const vk::Device& device,
    const vk::detail::DispatchLoaderDynamic& dld,
    const vk::Image& image,
    uint32_t width,
    uint32_t height,
    uint32_t layer,
    const std::vector<uint8_t>& pixels
) {
    std::memcpy(c.mapped, pixels.data(), pixels.size());
    auto cmd{*c.cmd};
    cmd.reset({}, dld);
    cmd.begin(vk::CommandBufferBeginInfo{
        .flags = vk::CommandBufferUsageFlagBits::eOneTimeSubmit}, dld);
    imageBarrier(cmd, dld, image, 1, {}, vk::AccessFlagBits::eTransferWrite,
                 vk::ImageLayout::eUndefined, vk::ImageLayout::eTransferDstOptimal,
                 vk::PipelineStageFlagBits::eTopOfPipe,
                 vk::PipelineStageFlagBits::eTransfer);
    const vk::BufferImageCopy region{
        .bufferOffset = 0,
        .bufferRowLength = 0,
        .bufferImageHeight = 0,
        .imageSubresource = {
            .aspectMask = vk::ImageAspectFlagBits::eColor,
            .baseArrayLayer = layer,
            .layerCount = 1,
        },
        .imageOffset = {0, 0, 0},
        .imageExtent = {width, height, 1},
    };
    cmd.copyBufferToImage(*c.buffer, image, vk::ImageLayout::eTransferDstOptimal, 1, &region, dld);
    imageBarrier(cmd, dld, image, 1, vk::AccessFlagBits::eTransferWrite,
                 vk::AccessFlagBits::eMemoryRead | vk::AccessFlagBits::eMemoryWrite,
                 vk::ImageLayout::eTransferDstOptimal, vk::ImageLayout::eGeneral,
                 vk::PipelineStageFlagBits::eTransfer,
                 vk::PipelineStageFlagBits::eAllCommands);
    cmd.end(dld);
    const vk::SubmitInfo submit{.commandBufferCount = 1, .pCommandBuffers = &cmd};
    c.queue.submit(submit, nullptr, dld);
    c.queue.waitIdle(dld);
}

void readbackFrame13(
    const CopyCtx& c,
    const vk::Device& device,
    const vk::detail::DispatchLoaderDynamic& dld,
    const vk::Image& image,
    uint32_t width,
    uint32_t height,
    std::vector<uint8_t>& pixels
) {
    auto cmd{*c.cmd};
    cmd.reset({}, dld);
    cmd.begin(vk::CommandBufferBeginInfo{
        .flags = vk::CommandBufferUsageFlagBits::eOneTimeSubmit}, dld);
    // lsfg leaves the destination image in eGeneral; copying directly from
    // that layout avoids disturbing its pipeline state.
    const vk::BufferImageCopy region{
        .bufferOffset = 0,
        .bufferRowLength = 0,
        .bufferImageHeight = 0,
        .imageSubresource = {
            .aspectMask = vk::ImageAspectFlagBits::eColor,
            .baseArrayLayer = 0,
            .layerCount = 1,
        },
        .imageOffset = {0, 0, 0},
        .imageExtent = {width, height, 1},
    };
    cmd.copyImageToBuffer(image, vk::ImageLayout::eGeneral, *c.buffer, 1, &region, dld);
    cmd.end(dld);
    const vk::SubmitInfo submit{.commandBufferCount = 1, .pCommandBuffers = &cmd};
    c.queue.submit(submit, nullptr, dld);
    c.queue.waitIdle(dld);
    std::memcpy(pixels.data(), c.mapped, pixels.size());
}

// Templated so the discarded branch is genuinely not instantiated: lsfg-vk 2.0
// has no Context::readback, and a plain if constexpr outside a template would
// still type-check that call.
template <typename ContextT>
void readbackGenerated(ContextT& ctx,
        const std::optional<CopyCtx>& copy,
        const vk::Device& device,
        const vk::detail::DispatchLoaderDynamic& dld,
        const vk::Image& destination,
        uint32_t width, uint32_t height,
        std::vector<uint8_t>& output) {
    if constexpr (has_readback<ContextT>::value) {
        if (copy) ctx.readback(output);
        else readbackFrame(device, dld, destination, width, height, output);
    } else {
        if (copy) readbackFrame13(*copy, device, dld, destination, width, height, output);
        else readbackFrame(device, dld, destination, width, height, output);
    }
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
#ifdef _WIN32
        (void)path; (void)bytes;
        fail("Shared memory output is not supported on Windows");
#else
        fd = ::open(path.c_str(), O_RDWR | O_CREAT | O_TRUNC, 0600);
        if (fd < 0) fail("Cannot create shared output file: " + path);
        if (::ftruncate(fd, static_cast<off_t>(bytes)) != 0)
            fail("Cannot size shared output file");
        void* map = ::mmap(nullptr, bytes, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (map == MAP_FAILED) fail("Cannot mmap shared output file");
        data = static_cast<uint8_t*>(map);
        size = bytes;
#endif
    }

    void write(const std::vector<uint8_t>& frame) {
        if (offset + frame.size() > size) fail("Shared output buffer full");
        std::memcpy(data + offset, frame.data(), frame.size());
        offset += frame.size();
    }

    ~SharedWriter() {
#ifndef _WIN32
        if (data) ::munmap(data, size);
        if (fd >= 0) ::close(fd);
#endif
    }
};

struct SharedReader {
    int fd{-1};
    uint8_t* data{nullptr};
    size_t mapped{0};

    explicit SharedReader(const std::string& path) {
#ifdef _WIN32
        (void)path;
        fail("Shared memory input is not supported on Windows");
#else
        fd = ::open(path.c_str(), O_RDONLY);
        if (fd < 0) fail("Cannot open shared input file: " + path);
#endif
    }

    void grow(size_t bytes) {
#ifdef _WIN32
        (void)bytes;
        fail("Shared memory input is not supported on Windows");
#else
        if (bytes <= mapped) return;
        if (data) ::munmap(data, mapped);
        void* map = ::mmap(nullptr, bytes, PROT_READ, MAP_PRIVATE, fd, 0);
        if (map == MAP_FAILED) fail("Cannot mmap shared input file");
        data = static_cast<uint8_t*>(map);
        mapped = bytes;
#endif
    }

    const uint8_t* frame(size_t index, size_t frameBytes) {
#ifdef _WIN32
        (void)index; (void)frameBytes;
        fail("Shared memory input is not supported on Windows");
#else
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
#endif
    }

    ~SharedReader() {
#ifndef _WIN32
        if (data) ::munmap(data, mapped);
        if (fd >= 0) ::close(fd);
#endif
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
#ifdef _WIN32
    // Raw RGBA frames contain arbitrary bytes; text mode would treat 0x1A
    // as EOF and stop generation immediately.
    _setmode(_fileno(stdin), _O_BINARY);
    _setmode(_fileno(stdout), _O_BINARY);
#endif
    try {
        const Options opts{parseArgs(argc, argv)};

        vk::detail::DispatchLoaderDynamic dld{};
        auto vkInstance{vkhelper::createInstance(dld, "lsfg-vfi", vk::ApiVersion14)};
        auto physdev{vkhelper::findPhysicalDevice(dld, *vkInstance, opts.gpu)};
        auto device{createDevice(dld, physdev, opts.advancedLog)};
        if (opts.advancedLog) std::cerr << "[bridge] createDevice returned\n";
        // Validate the color options up front so a typo fails before any
        // Vulkan work, regardless of which model ends up being used.
        const ColorFormat requestedColor{parseBitDepth(opts.bitDepth)};
        const lsfgvk::ColorSpace requestedColorSpace{parseColorSpace(opts.colorSpace)};
        const lsfgvk::TransferFunction requestedTransfer{
            parseTransferFunction(opts.transferFunction)};
        const vk::DeviceSize stagingBytes{
            static_cast<vk::DeviceSize>(opts.width) * opts.height *
            requestedColor.bytesPerPixel * 2};
        // Host image copy on the imported R16-SFLOAT image crashes the
        // Intel driver (the image must carry lsfg-vk's exact usage for
        // the FD import to match its allocation). The staging-buffer
        // transfer path works for every format, so use it for 16-bit.
        if (requestedColor.depth == lsfgvk::BitDepth::R16G16B16A16 &&
            gHostImageCopy) {
            if (opts.advancedLog) std::cerr << "[bridge] 16-bit: using staging-buffer copy\n";
            gHostImageCopy = false;
        }
        std::optional<CopyCtx> copy;
        if (!gHostImageCopy) copy.emplace(makeCopyCtx(dld, *device, physdev, stagingBytes));

        if (opts.advancedLog) {
            std::cerr << "[bridge] Initializing lsfg on " << opts.width << "x" << opts.height
                      << " flow=" << opts.flow << " x" << opts.multiplier
                      << " perf=" << (opts.performance ? "on" : "off")
                      << " fp16=" << (opts.fp16 ? "on" : "off") << "\n";
        }

        const lsfgvk::Instance lsfgInstance{
            opts.gpu, std::filesystem::path(opts.dll), opts.fp16
        };
        lsfgvk::Model model{lsfgvk::Model::LSFG3_1};
        bool performance{opts.performance};
        if (opts.model == "4.0") {
            const auto supported{lsfgInstance.supportedModels()};
            if (std::find(supported.begin(), supported.end(), lsfgvk::Model::LSFG4_0)
                    != supported.end()) {
                model = lsfgvk::Model::LSFG4_0;
                performance = false; // 4.0 has no performance mode
            } else {
                if (opts.advancedLog) {
                    std::cerr << "[bridge] Model 4.0 requested, but the DLL has no "
                                 "LSFG 4 shaders; using 3.1\n";
                }
            }
        }
        // Bit depth / color space / transfer function only have an HDR
        // variant in the LSFG 4.0 signature; on 3.1 the external images
        // stay RGBA8. If 4.0 was requested but unavailable (fallback to
        // 3.1 above), likewise stay on the 8-bit sRGB path.
        const bool useColor{model == lsfgvk::Model::LSFG4_0};
        if (!useColor && opts.bitDepth != "8" && opts.advancedLog) {
            std::cerr << "[bridge] --bit-depth " << opts.bitDepth
                      << " needs LSFG 4.0; using 8-bit instead\n";
        }
        const ColorFormat color{
            useColor ? requestedColor
                     : ColorFormat{lsfgvk::BitDepth::R8G8B8A8,
                                   vk::Format::eR8G8B8A8Unorm, 4}};
        const lsfgvk::ColorSpace colorSpace{
            useColor ? requestedColorSpace : lsfgvk::ColorSpace::SRGB};
        const lsfgvk::TransferFunction transferFunction{
            useColor ? requestedTransfer : lsfgvk::TransferFunction::SRGB};
        if (useColor && opts.advancedLog) {
            std::cerr << "[bridge] color: bit-depth=" << opts.bitDepth
                      << " color-space=" << opts.colorSpace
                      << " transfer=" << opts.transferFunction << "\n";
        }

        lsfgvk::Context ctx{
            lsfgInstance, opts.width, opts.height, model,
            opts.flow, performance,
            color.depth, colorSpace, transferFunction
        };

        const auto fds{ctx.exportFds()};
        // 8/10-bit take the host-image-copy path, which needs
        // eHostTransfer usage. For 16-bit that flag changes the memory
        // requirements so the FD import no longer matches lsfg-vk's
        // allocation; there we mirror lsfg-vk's exact usage and use
        // the staging-buffer transfer path instead (see above).
        const bool is16{color.depth == lsfgvk::BitDepth::R16G16B16A16};
        const auto [source, sourceMemory] = importImage(
            dld, *device, physdev, opts.width, opts.height,
            color.format, 2,
            is16 ? (vk::ImageUsageFlagBits::eStorage
                        | vk::ImageUsageFlagBits::eSampled
                        | vk::ImageUsageFlagBits::eTransferDst)
                 : vk::ImageUsageFlagBits::eHostTransfer,
            fds.sourceFd
        );
        const auto [destination, destinationMemory] = importImage(
            dld, *device, physdev, opts.width, opts.height,
            color.format, 1,
            is16 ? (vk::ImageUsageFlagBits::eStorage
                        | vk::ImageUsageFlagBits::eSampled
                        | vk::ImageUsageFlagBits::eTransferSrc)
                 : vk::ImageUsageFlagBits::eHostTransfer,
            fds.destinationFd
        );
        if (copy) {
            transitionToGeneral13(*copy, *device, dld, *source, 2);
            transitionToGeneral13(*copy, *device, dld, *destination, 1);
        } else {
            transitionToGeneral(*device, dld, *source, 2);
            transitionToGeneral(*device, dld, *destination, 1);
        }

        // Import lsfg's timeline semaphore so each generated frame can be
        // read back before the next one overwrites the destination image.
        auto semaphore{vkhelper::createSemaphore(dld, *device, true, true)};
        vkhelper::importSemaphoreFd(dld, *device, *semaphore, fds.syncFd);
        uint64_t timelineValue{1};

        const size_t frameBytes{
            static_cast<size_t>(opts.width) * opts.height * color.bytesPerPixel};
        std::vector<uint8_t> input(frameBytes);
        std::vector<uint8_t> output(frameBytes);
        const uint32_t generated{opts.multiplier - 1};

        uint64_t frameIndex{0};
        const auto start{std::chrono::steady_clock::now()};

#ifndef _WIN32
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
                if (opts.advancedLog) std::cerr << "[bridge] low RAM — skipping large pipe buffers\n";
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
            if (opts.advancedLog) {
                std::cerr << "[bridge] pipe buffers: in "
                          << (inSize > 0 ? inSize / 1024 : 0) << " KB, out "
                          << (outSize > 0 ? outSize / 1024 : 0) << " KB\n";
            }
        }
#else
        bool useBigPipes{false}; // pipe resizing is Linux-only
#endif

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
                if (opts.advancedLog) std::cerr << "[bridge] Shared-memory input + output enabled\n";
            } else {
                if (opts.advancedLog) std::cerr << "[bridge] Shared-memory input enabled (output streams)\n";
            }
        }

        const auto emit = [&](const std::vector<uint8_t>& frame) {
            if (writer) writer->write(frame);
            else writeAll(STDOUT_FILENO, frame);
        };
        const auto nextFrame = [&]() -> bool {
            if (reader) {
                if (frameIndex >= opts.frameCount) return false;
                const uint8_t* src{reader->frame(frameIndex, frameBytes)};
                std::memcpy(input.data(), src, frameBytes);
                return true;
            }
            return readExact(STDIN_FILENO, input, frameBytes);
        };

        if (opts.sceneDetect && color.depth != lsfgvk::BitDepth::R8G8B8A8) {
            if (opts.advancedLog) std::cerr << "[bridge] --scene-detect needs 8-bit frames; disabled\n";
        }
        const size_t sampleCount{
            (static_cast<size_t>(opts.width) + 7) / 8 *
            ((static_cast<size_t>(opts.height) + 7) / 8)};
        std::vector<uint8_t> prevSamples(sampleCount, 0), curSamples(sampleCount, 0);
        uint32_t sceneCuts{0};

        // Log number precision: rounded (75 fps, 0.15ms) normally,
        // full precision with --advanced-log.
        const auto fmtNum = [](double v, int decimals) -> std::string {
            std::ostringstream oss;
            if (decimals >= 0) oss << std::fixed << std::setprecision(decimals);
            oss << v;
            return oss.str();
        };
        const int fpsDecimals = opts.advancedLog ? -1 : 0;
        const int msDecimals = opts.advancedLog ? -1 : 2;
        const int secsDecimals = opts.advancedLog ? -1 : 2;

        auto lastEnd{Clock::now()};
        while (nextFrame()) {
            // Time spent in the blocking stdin read since the last iteration.
            if (!reader)
                readMs += std::chrono::duration_cast<Ms>(Clock::now() - lastEnd).count();

            bool sceneCut{false};
            // sampleLuma reads packed RGBA8; it does not apply to the
            // 10-bit packed or 16-bit float layouts.
            if (opts.sceneDetect &&
                color.depth == lsfgvk::BitDepth::R8G8B8A8) {
                sampleLuma(input, opts.width, opts.height, curSamples);
                if (frameIndex > 0) {
                    uint64_t total{0};
                    for (size_t i{0}; i < sampleCount; ++i) {
                        total += static_cast<uint64_t>(std::abs(
                            static_cast<int>(curSamples[i]) - static_cast<int>(prevSamples[i])));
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
                if (copy) {
                    uploadFrame13(*copy, *device, dld, *source, opts.width, opts.height,
                                  static_cast<uint32_t>(frameIndex % 2), input);
                } else {
                    uploadFrame(*device, dld, *source, opts.width, opts.height,
                                static_cast<uint32_t>(frameIndex % 2), input);
                }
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

                if (frameIndex > 0 && !sceneCut) {
                    measure([&] {
                        readbackGenerated(ctx, copy, *device, dld, *destination,
                                          opts.width, opts.height, output);
                    }, readbackMs);
                    measure([&] { emit(output); }, writeMs);
                } else {
                    // First frame, or a scene cut: the two source frames are
                    // unrelated, so interpolation would ghost. Hold the current
                    // frame instead and keep the output length unchanged.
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
                          << fmtNum(frameIndex / secs, fpsDecimals) << " fps\n"
                          << "[timing] read " << fmtNum(readMs / frameIndex, msDecimals) << "ms"
                          << " | upload " << fmtNum(uploadMs / frameIndex, msDecimals) << "ms"
                          << " | generate " << fmtNum(generateMs / frameIndex, msDecimals) << "ms"
                          << " | readback " << fmtNum(readbackMs / frameIndex, msDecimals) << "ms"
                          << " | write " << fmtNum(writeMs / frameIndex, msDecimals) << "ms\n";
            }
        }

        ctx.idle();
        if (frameIndex > 0 && frameIndex % 30 != 0) {
            std::cerr << "[timing] read " << fmtNum(readMs / frameIndex, msDecimals) << "ms"
                      << " | upload " << fmtNum(uploadMs / frameIndex, msDecimals) << "ms"
                      << " | generate " << fmtNum(generateMs / frameIndex, msDecimals) << "ms"
                      << " | readback " << fmtNum(readbackMs / frameIndex, msDecimals) << "ms"
                      << " | write " << fmtNum(writeMs / frameIndex, msDecimals) << "ms\n";
        }
        const double secs{std::chrono::duration<double>(
            std::chrono::steady_clock::now() - start).count()};
        const uint64_t written{frameIndex * opts.multiplier};
        std::cerr << "[bridge] Done: " << frameIndex << " input frames, "
                  << written << " output frames in " << fmtNum(secs, secsDecimals) << "s\n";
        if (opts.sceneDetect)
            std::cerr << "[bridge] scene cuts held: " << sceneCuts << "\n";
        return EXIT_SUCCESS;
    } catch (const char* e) {
        // lsfg-vk/vkhelper sometimes throw string literals, which would
        // otherwise escape main and abort the process.
        std::cerr << "[bridge] Error: " << e << "\n";
        return EXIT_FAILURE;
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
    } catch (...) {
        std::cerr << "[bridge] Error: unknown exception\n";
        return EXIT_FAILURE;
    }
}

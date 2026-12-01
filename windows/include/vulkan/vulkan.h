#ifndef LSFGVFI_WINDOWS_VULKAN_H
#define LSFGVFI_WINDOWS_VULKAN_H

// Minimal C header entry point for the vendored Vulkan-Hpp headers. The
// Linux build uses the system vulkan/vulkan.h; on Windows we provide this
// shim so the vendored vulkan_core.h / vk_platform.h are used instead.
#ifndef VK_USE_PLATFORM_WIN32_KHR
#define VK_USE_PLATFORM_WIN32_KHR 1
#endif
#include <vulkan_core.h>

#endif

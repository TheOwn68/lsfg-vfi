# Build the lsfg-vfi bridge.
# Requires the lsfg-vk SOURCE tree (CC-BY-NC-ND-4.0) — supplied by the user.

CXX ?= g++
CXXFLAGS ?= -std=c++20 -O2 -flto

VENDOR := bridge/vendor
BUILD := build

# Path to lsfg-vk source root (contains lsfg-vk-pipeline/).
# Override with: make LSFG_SRC=/path/to/lsfg-vk/src
LSFG_SRC ?= $(HOME)/lsfg-vk/src

PIPELINE_SRCS := \
	$(LSFG_SRC)/lsfg-vk-pipeline/src/lsfgvk.cpp \
	$(LSFG_SRC)/lsfg-vk-pipeline/src/library.cpp \
	$(LSFG_SRC)/lsfg-vk-pipeline/src/library/dll.cpp \
	$(wildcard $(LSFG_SRC)/lsfg-vk-pipeline/src/library/patch.cpp) \
	$(LSFG_SRC)/lsfg-vk-pipeline/src/pipeline.cpp \
	$(LSFG_SRC)/lsfg-vk-pipeline/src/pipelines/v3_1.cpp \
	$(wildcard $(LSFG_SRC)/lsfg-vk-pipeline/src/pipelines/v4_0.cpp) \
	$(LSFG_SRC)/lsfg-vk-helper/src/vkhelper.cpp

INCLUDES := \
	-I$(VENDOR) \
	-I$(VENDOR)/vulkan \
	-I$(LSFG_SRC)/lsfg-vk-pipeline/include \
	-I$(LSFG_SRC)/lsfg-vk-pipeline/src \
	-I$(LSFG_SRC)/lsfg-vk-pipeline/shaders \
	-I$(LSFG_SRC)/lsfg-vk-helper/include

.PHONY: all clean check
all: $(BUILD)/bridge

$(BUILD)/bridge: bridge/bridge.cpp $(PIPELINE_SRCS)
	mkdir -p $(BUILD)
	$(CXX) $(CXXFLAGS) bridge/bridge.cpp $(PIPELINE_SRCS) \
		$(INCLUDES) -lvulkan -o $@

check:
	@test -d "$(LSFG_SRC)" || { echo "lsfg-vk source not found at $(LSFG_SRC)"; echo "Set LSFG_SRC=/path/to/lsfg-vk/src"; exit 1; }
	@echo "lsfg-vk source OK: $(LSFG_SRC)"

clean:
	rm -rf $(BUILD)

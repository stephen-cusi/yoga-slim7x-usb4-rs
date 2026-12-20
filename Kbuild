# SPDX-License-Identifier: GPL-2.0-only
# Legacy glue is intentionally not buildable in stage 1: incomplete HAL.
# Do not advertise a functional module until probe, PM, NHI and IRQ
# bindings are connected and compiled against the pinned kernel.
ifneq ($(filter y m,$(CONFIG_USB4_QCOM_X1_YOGA_RS)),)
$(error USB4_QCOM_X1_YOGA_RS is a legacy prototype; use scripts/build-kernel.sh for the stage-1 C reference)
endif

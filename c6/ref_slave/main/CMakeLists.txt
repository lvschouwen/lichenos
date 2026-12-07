# SPDX-FileCopyrightText: 2026 Lucas van Schouwen
# SPDX-License-Identifier: Apache-2.0
# The backlight driver is the production C6 image's own file, compiled by path (not copied), so the two cannot drift.
idf_component_register(SRCS "ref_slave.c" "link_ref.c" "ref_service.c"
                            "../../main/backlight.c" "../../main/backlight_cmd.c"
                       INCLUDE_DIRS "." "../../main"
                       PRIV_REQUIRES esp_driver_sdio esp_driver_ledc esp_driver_gpio esp_timer esp_rom esp_system
                                     esp_app_format app_update esp_partition bootloader_support)

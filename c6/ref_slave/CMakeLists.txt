# SPDX-FileCopyrightText: 2026 Lucas van Schouwen
# SPDX-License-Identifier: Apache-2.0
# Temporary C reference SDIO slave for the C6 (#723), a separate IDF project: c6/'s own image stays what the C0 recovery
# drill restores. Deleted after C3. Build: IDF_TARGET=esp32c6 idf.py -C c6/ref_slave build (see check.sh).
cmake_minimum_required(VERSION 3.16)

# Only the components the code names and what they need: no Wi-Fi, Bluetooth, esp_hosted or 802.15.4 gets built in
set(COMPONENTS main)
include($ENV{IDF_PATH}/tools/cmake/project.cmake)
project(ref_slave)

cmake_minimum_required(VERSION 3.16)
project(host_tests)

# Set C standard
set(CMAKE_C_STANDARD 99)
set(CMAKE_C_STANDARD_REQUIRED ON)

message(STATUS "Host test compiler: ${CMAKE_C_COMPILER}")
message(STATUS "Host test compiler ID: ${CMAKE_C_COMPILER_ID}")
message(STATUS "Host test compiler version: ${CMAKE_C_COMPILER_VERSION}")

# Enable testing
enable_testing()

# ASan + UBSan on every host test (#196): memory bugs in pure logic fail here, not on the badge.
# -DHOST_SANITIZE=OFF builds without them (e.g. under valgrind).
option(HOST_SANITIZE "Build host tests with AddressSanitizer and UndefinedBehaviorSanitizer" ON)
if(HOST_SANITIZE)
    add_compile_options(-fsanitize=address,undefined -fno-sanitize-recover=all -fno-omit-frame-pointer)
    add_link_options(-fsanitize=address,undefined)
    # Vendored ed25519 (ref10, MeshCore submodule) left-shifts negative values by design; GCC defines the result
    file(GLOB ED25519_SRCS ${CMAKE_CURRENT_SOURCE_DIR}/../meshcore/lib/ed25519/*.c)
    set_source_files_properties(${ED25519_SRCS} PROPERTIES COMPILE_OPTIONS -fno-sanitize=shift-base)
endif()


add_executable(c6_image_test
    ${CMAKE_CURRENT_SOURCE_DIR}/c6_image_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/c6link/c6_image.c
)

target_compile_options(c6_image_test PRIVATE
    -Wall
    -Wextra
    -Werror
)

target_include_directories(c6_image_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/c6link)
add_test(NAME c6_image_test COMMAND c6_image_test)

add_executable(c6_boot_policy_test
    ${CMAKE_CURRENT_SOURCE_DIR}/c6_boot_policy_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/c6link/c6_boot_policy.c
)

target_compile_options(c6_boot_policy_test PRIVATE
    -Wall
    -Wextra
    -Werror
)

target_include_directories(c6_boot_policy_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/c6link)
add_test(NAME c6_boot_policy_test COMMAND c6_boot_policy_test)

add_executable(c6_watch_test
    ${CMAKE_CURRENT_SOURCE_DIR}/c6_watch_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/c6link/c6_watch.c
)

target_compile_options(c6_watch_test PRIVATE
    -Wall
    -Wextra
    -Werror
)

target_include_directories(c6_watch_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/c6link)
add_test(NAME c6_watch_test COMMAND c6_watch_test)

# c6link's hooks to the layers above it (#223): an unset hook does its default
add_executable(c6_hooks_test
    ${CMAKE_CURRENT_SOURCE_DIR}/c6_hooks_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/c6link/c6_hooks.c
)
target_compile_options(c6_hooks_test PRIVATE -Wall -Wextra -Werror)
target_include_directories(c6_hooks_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/c6link)
add_test(NAME c6_hooks_test COMMAND c6_hooks_test)

add_executable(ota_proto_test
    ${CMAKE_CURRENT_SOURCE_DIR}/ota_proto_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota/ota_proto.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota/sha256.c
)

target_include_directories(ota_proto_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_definitions(ota_proto_test PRIVATE OTA_PARTITIONS_CSV="${CMAKE_CURRENT_SOURCE_DIR}/../firmware/partitions.csv")

target_compile_options(ota_proto_test PRIVATE
    -Wall
    -Wextra
    -Werror
)

add_test(NAME ota_proto_test COMMAND ota_proto_test)

add_executable(ota_autooff_test
    ${CMAKE_CURRENT_SOURCE_DIR}/ota_autooff_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota/ota_autooff.c
)
target_include_directories(ota_autooff_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota)
target_compile_options(ota_autooff_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME ota_autooff_test COMMAND ota_autooff_test)

add_executable(ota_pieces_test
    ${CMAKE_CURRENT_SOURCE_DIR}/ota_pieces_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota/ota_pieces.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota/sha256.c
)

target_include_directories(ota_pieces_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota)

target_compile_options(ota_pieces_test PRIVATE
    -Wall
    -Wextra
    -Werror
)

add_test(NAME ota_pieces_test COMMAND ota_pieces_test)

add_executable(ota_sd_stream_test
    ${CMAKE_CURRENT_SOURCE_DIR}/ota_sd_stream_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota/ota_sd_stream.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota/sha256.c
)
target_include_directories(ota_sd_stream_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota)
target_compile_options(ota_sd_stream_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME ota_sd_stream_test COMMAND ota_sd_stream_test)

# The inflate rules of compressed uploads (#298); the host's zlib stands in for the badge's ROM tinfl (test only)
find_package(ZLIB)
if(NOT ZLIB_FOUND)
    message(FATAL_ERROR "host tests need the zlib headers (ota_inflate_test, #298): install zlib1g-dev (Debian, Ubuntu), "
                        "zlib-devel (Fedora) or zlib (Arch)")
endif()
add_executable(ota_inflate_test
    ${CMAKE_CURRENT_SOURCE_DIR}/ota_inflate_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota/ota_inflate.c
)
target_include_directories(ota_inflate_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota)
target_link_libraries(ota_inflate_test PRIVATE ZLIB::ZLIB)
target_compile_options(ota_inflate_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME ota_inflate_test COMMAND ota_inflate_test)

add_executable(psram_pattern_test
    ${CMAKE_CURRENT_SOURCE_DIR}/psram_pattern_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/psram_guard/psram_pattern.c
)
target_include_directories(psram_pattern_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/psram_guard)
target_compile_options(psram_pattern_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME psram_pattern_test COMMAND psram_pattern_test)

add_executable(psram_rotation_test
    ${CMAKE_CURRENT_SOURCE_DIR}/psram_rotation_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/psram_guard/psram_rotation.c
)
target_include_directories(psram_rotation_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/psram_guard)
target_compile_options(psram_rotation_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME psram_rotation_test COMMAND psram_rotation_test)

add_executable(psram_speed_test
    ${CMAKE_CURRENT_SOURCE_DIR}/psram_speed_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/psram_guard/psram_speed_logic.c
)
target_include_directories(psram_speed_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/psram_guard)
target_compile_options(psram_speed_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME psram_speed_test COMMAND psram_speed_test)

add_executable(psram_tuning_test
    ${CMAKE_CURRENT_SOURCE_DIR}/psram_tuning_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/psram_guard/psram_tuning.c
)
target_include_directories(psram_tuning_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/psram_guard)
target_compile_options(psram_tuning_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME psram_tuning_test COMMAND psram_tuning_test)

add_executable(psram_heap_test
    ${CMAKE_CURRENT_SOURCE_DIR}/psram_heap_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/psram_guard/psram_heap.c
)
target_include_directories(psram_heap_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/psram_guard)
target_compile_options(psram_heap_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME psram_heap_test COMMAND psram_heap_test)

add_executable(psram_dma_test
    ${CMAKE_CURRENT_SOURCE_DIR}/psram_dma_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/psram_guard/psram_dma.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/psram_guard/psram_pattern.c
)
target_include_directories(psram_dma_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/psram_guard)
target_compile_options(psram_dma_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME psram_dma_test COMMAND psram_dma_test)

# psram_guard/psram_nvs.c (#325): the guard's NVS writes check every call and report a failure through nvs_fail
add_executable(psram_nvs_test ${CMAKE_CURRENT_SOURCE_DIR}/psram_nvs_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/psram_guard/psram_nvs.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console/nvs_fail.c)
target_include_directories(psram_nvs_test BEFORE PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/stubs)
target_include_directories(psram_nvs_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/psram_guard
                           ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_options(psram_nvs_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME psram_nvs_test COMMAND psram_nvs_test)

add_executable(ui_perf_stats_test
    ${CMAKE_CURRENT_SOURCE_DIR}/ui_perf_stats_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/ui_perf_stats.c
)
target_include_directories(ui_perf_stats_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(ui_perf_stats_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME ui_perf_stats_test COMMAND ui_perf_stats_test)

# The "fw mem" heap line with totals and percentages (#205)
add_executable(mem_fmt_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mem_fmt_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console/mem_fmt.c
)
target_include_directories(mem_fmt_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_options(mem_fmt_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mem_fmt_test COMMAND mem_fmt_test)

# "fw mem diff" (#547): which internal blocks appeared or went between two heap walks
add_executable(mem_diff_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mem_diff_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console/mem_diff.c
)
target_include_directories(mem_diff_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_options(mem_diff_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mem_diff_test COMMAND mem_diff_test)

# Directory walks in bounded slices (#471): the rule that keeps a walk from holding its core past the watchdog
add_executable(walk_pace_test
    ${CMAKE_CURRENT_SOURCE_DIR}/walk_pace_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console/walk_slice.c
)
target_include_directories(walk_pace_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_options(walk_pace_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME walk_pace_test COMMAND walk_pace_test)

# When the DMA heap's low-water mark fell (#256): the step detection behind "fw mem"'s dma_low lines
add_executable(dma_low_test
    ${CMAKE_CURRENT_SOURCE_DIR}/dma_low_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/dma_low.c
)
target_include_directories(dma_low_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os)
target_compile_options(dma_low_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME dma_low_test COMMAND dma_low_test)

# A low-water mark per heap that can be reset (#410): "fw mem window"
add_executable(mem_window_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mem_window_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/mem_window.c
)
target_include_directories(mem_window_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os)
target_compile_options(mem_window_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mem_window_test COMMAND mem_window_test)

add_executable(about_dev_test
    ${CMAKE_CURRENT_SOURCE_DIR}/about_dev_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/about_dev.c
)
target_include_directories(about_dev_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(about_dev_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME about_dev_test COMMAND about_dev_test)

add_executable(bench_calc_test
    ${CMAKE_CURRENT_SOURCE_DIR}/bench_calc_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/bench_calc.c
)
target_include_directories(bench_calc_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(bench_calc_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME bench_calc_test COMMAND bench_calc_test)

add_executable(stress_calc_test
    ${CMAKE_CURRENT_SOURCE_DIR}/stress_calc_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/stress_calc.c
)
target_include_directories(stress_calc_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(stress_calc_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME stress_calc_test COMMAND stress_calc_test)

add_executable(attention_policy_test
    ${CMAKE_CURRENT_SOURCE_DIR}/attention_policy_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/attention_policy.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/backlight_level.c
)
target_include_directories(attention_policy_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(attention_policy_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME attention_policy_test COMMAND attention_policy_test)

add_executable(idle_policy_test
    ${CMAKE_CURRENT_SOURCE_DIR}/idle_policy_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/idle_policy.c
)
target_include_directories(idle_policy_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(idle_policy_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME idle_policy_test COMMAND idle_policy_test)

add_executable(restart_frame_test
    ${CMAKE_CURRENT_SOURCE_DIR}/restart_frame_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/restart_frame.c
)
target_include_directories(restart_frame_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(restart_frame_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME restart_frame_test COMMAND restart_frame_test)

add_executable(draw_stack_test
    ${CMAKE_CURRENT_SOURCE_DIR}/draw_stack_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/draw_stack.c
)
target_include_directories(draw_stack_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(draw_stack_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME draw_stack_test COMMAND draw_stack_test)

add_executable(backlight_cmd_test
    ${CMAKE_CURRENT_SOURCE_DIR}/backlight_cmd_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../c6/main/backlight_cmd.c
)

target_include_directories(backlight_cmd_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../c6/main)

target_compile_options(backlight_cmd_test PRIVATE
    -Wall
    -Wextra
    -Werror
)

add_test(NAME backlight_cmd_test COMMAND backlight_cmd_test)

add_executable(backlight_level_test
    ${CMAKE_CURRENT_SOURCE_DIR}/backlight_level_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/backlight_level.c
)
target_include_directories(backlight_level_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board)
target_compile_options(backlight_level_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME backlight_level_test COMMAND backlight_level_test)

add_executable(reg_row_text_test
    ${CMAKE_CURRENT_SOURCE_DIR}/reg_row_text_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/reg_row_text.c
)
target_include_directories(reg_row_text_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(reg_row_text_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME reg_row_text_test COMMAND reg_row_text_test)

add_executable(r16_hold_test
    ${CMAKE_CURRENT_SOURCE_DIR}/r16_hold_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/r16_hold.c
)
target_include_directories(r16_hold_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board)
target_compile_options(r16_hold_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME r16_hold_test COMMAND r16_hold_test)

add_executable(uart_lend_test
    ${CMAKE_CURRENT_SOURCE_DIR}/uart_lend_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/uart_lend.c
)
target_include_directories(uart_lend_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board)
target_compile_options(uart_lend_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME uart_lend_test COMMAND uart_lend_test)

add_executable(display_rot_test
    ${CMAKE_CURRENT_SOURCE_DIR}/display_rot_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/display_rot.c
)
target_include_directories(display_rot_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board)
target_compile_options(display_rot_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME display_rot_test COMMAND display_rot_test)

add_executable(display_flip_test
    ${CMAKE_CURRENT_SOURCE_DIR}/display_flip_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/display_flip.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/display_rot.c
)
target_include_directories(display_flip_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board)
target_compile_options(display_flip_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME display_flip_test COMMAND display_flip_test)

# The rotation engine chosen at runtime (#468): order of strips, PPA transfers, copy-back and swap request
add_executable(display_engine_test
    ${CMAKE_CURRENT_SOURCE_DIR}/display_engine_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/display_engine.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/display_flip.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/display_rot.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/display_video_state.c
)
target_include_directories(display_engine_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board)
target_compile_options(display_engine_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME display_engine_test COMMAND display_engine_test)

# disp.engine's set path (#468 review): developer build and mode, the bad id, the lock around the switch
add_executable(reg_disp_engine_test
    ${CMAKE_CURRENT_SOURCE_DIR}/reg_disp_engine_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/reg_disp_engine.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/display_engine.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/display_flip.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/display_rot.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/display_video_state.c
)
target_include_directories(reg_disp_engine_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(reg_disp_engine_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME reg_disp_engine_test COMMAND reg_disp_engine_test)

add_executable(console_cmd_test
    ${CMAKE_CURRENT_SOURCE_DIR}/console_cmd_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console/console_cmd.c
)

target_compile_options(console_cmd_test PRIVATE
    -Wall
    -Wextra
    -Werror
)

target_include_directories(console_cmd_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console
                           ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
add_test(NAME console_cmd_test COMMAND console_cmd_test)

add_executable(lora_proto_test
    ${CMAKE_CURRENT_SOURCE_DIR}/lora_proto_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/lora/lora_proto.c
)

target_include_directories(lora_proto_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../shared/lora)

target_compile_options(lora_proto_test PRIVATE
    -Wall
    -Wextra
    -Werror
)

add_test(NAME lora_proto_test COMMAND lora_proto_test)

# The settings registry core (#308): parse, range, format, find, the set/serve rules (UNKNOWN, GUARDED, read-back)
add_executable(reg_test ${CMAKE_CURRENT_SOURCE_DIR}/reg_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../shared/reg/reg.c)
target_include_directories(reg_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../shared/reg)
target_compile_options(reg_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME reg_test COMMAND reg_test)

# The C6's settings registry (#309): its table against reg_ids.h, backlight duty <-> %, the SX1262 read-back decoders
add_executable(c6_reg_test
    ${CMAKE_CURRENT_SOURCE_DIR}/c6_reg_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../c6/main/reg_c6.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../c6/main/lora_readback.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../c6/main/backlight_cmd.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/reg/reg.c
)
target_include_directories(c6_reg_test PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR}/../c6/main
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/reg
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/lora
)
target_compile_options(c6_reg_test PRIVATE -Wall -Wextra -Werror)
target_link_libraries(c6_reg_test PRIVATE m)
add_test(NAME c6_reg_test COMMAND c6_reg_test)

# The P4's registry service (#310): the real P4 table, fw set rules (radio keys ERR guarded, no setter), the C6 keys'
# proxy cache (seq, late and unknown-type answers, age, stale after a reset), the old-C6 path, the applied-vs-requested
# match rules and the once-per-key mismatch
add_executable(reg_service_test ${CMAKE_CURRENT_SOURCE_DIR}/reg_service_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/reg/reg.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/reg_cmd.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/reg_proxy.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/reg_p4_table.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/reg_p4_psram.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/reg_p4_display.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/reg_p4_sensors.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/reg_p4_misc.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/reg_p4_settings.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/reg_p4_switch.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/switch_logic.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/settings_backup.c
    ${CMAKE_CURRENT_SOURCE_DIR}/reg_stubs_switch.c
    ${CMAKE_CURRENT_SOURCE_DIR}/reg_stubs_psram.c
    ${CMAKE_CURRENT_SOURCE_DIR}/reg_stubs_display.c
    ${CMAKE_CURRENT_SOURCE_DIR}/reg_stubs_sensors.c
    ${CMAKE_CURRENT_SOURCE_DIR}/reg_stubs_misc.c
    ${CMAKE_CURRENT_SOURCE_DIR}/reg_stubs_settings.c)
target_include_directories(reg_service_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../shared/reg
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(reg_service_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME reg_service_test COMMAND reg_service_test)

# ---- registry domain 0x11 psram.* (#316): this domain's agent adds its own test below and touches no other block -------
# (the rows are reg_p4_psram.c; reg_service_test above already links every row file and pins the split)
add_executable(psram_regs_test
    ${CMAKE_CURRENT_SOURCE_DIR}/psram_regs_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/psram_guard/psram_regs.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/psram_guard/psram_tuning.c)
target_include_directories(psram_regs_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/psram_guard
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/reg)
target_compile_options(psram_regs_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME psram_regs_test COMMAND psram_regs_test)
# reg_p4_psram.c and its stub take psram_reg_get's prototype from psram_reg.h, so a signature change fails the build
target_include_directories(reg_service_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/psram_guard)
# ---- end of the psram block ------------------------------------------------------------------------------

# ---- registry domain 0x12 disp.* (#317): this domain's agent adds its own test below and touches no other block -------
# (the rows are reg_p4_display.c; reg_service_test above already links every row file and pins the split)
add_executable(display_timing_test
    ${CMAKE_CURRENT_SOURCE_DIR}/display_timing_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/display_timing.c
)
target_include_directories(display_timing_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board)
target_compile_options(display_timing_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME display_timing_test COMMAND display_timing_test)
# ---- end of the display block ------------------------------------------------------------------------------

# ---- registry domain 0x13 sens.* (#318): this domain's agent adds its own test below and touches no other block -------
# (the rows are reg_p4_sensors.c; reg_service_test above already links every row file and pins the split)
add_executable(reg_sensors_test ${CMAKE_CURRENT_SOURCE_DIR}/reg_sensors_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/reg/reg.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/reg_p4_sensors.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/sensors/sensors_cfg.c)
target_include_directories(reg_sensors_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../shared/reg
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/sensors)
target_compile_options(reg_sensors_test PRIVATE -Wall -Wextra -Werror)
target_link_libraries(reg_sensors_test PRIVATE m)
add_test(NAME reg_sensors_test COMMAND reg_sensors_test)
# ---- end of the sensors block ------------------------------------------------------------------------------

# ---- registry domain 0x14 haptics.*, led.*, tz, hold.* (#319): this domain's agent adds its own test below and touches no other block -------
# (the rows are reg_p4_misc.c; reg_service_test above already links every row file and pins the split)
target_include_directories(reg_service_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_haptics
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_led ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/c6link
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_clock)
# The pure helpers of #319 (hp_duty_pct, led_pad_text, clock_tz_label) are tested in haptics_pattern_test, led_pattern_test
# and clock_local_test; the getters are ESP calls, checked on the bench
# ---- end of the misc block ------------------------------------------------------------------------------

# ---- registry domain 0x15 settings.* (#320): this domain's agent adds its own test below and touches no other block -------
# (the rows are reg_p4_settings.c; reg_service_test above already links every row file and pins the split)
add_executable(settings_fail_test ${CMAKE_CURRENT_SOURCE_DIR}/settings_fail_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/settings_fail.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/settings_reg.c)
target_include_directories(settings_fail_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../shared/reg
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os)
target_compile_options(settings_fail_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME settings_fail_test COMMAND settings_fail_test)
# reg_p4_settings.c and its stub take the getters' prototypes from settings_reg.h
# ---- end of the settings block ------------------------------------------------------------------------------

# The Wi-Fi registry keys (#311): the fixed country NL as the driver reports it, the regulatory log text, bandwidth
# mapping, the fw wifi tx|bw|ps alias replies and the wifi.* views
add_executable(wifi_reg_test ${CMAKE_CURRENT_SOURCE_DIR}/wifi_reg_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/reg/reg.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/reg_cmd.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/reg_wifi.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net/wifi_regdom.c)
target_include_directories(wifi_reg_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../shared/reg
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net)
target_compile_options(wifi_reg_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME wifi_reg_test COMMAND wifi_reg_test)

# The station's IPv6 addresses (#497): classes, the wifi.ip6 level, the address to show and its RFC 5952 text
add_executable(wifi_ip6_test ${CMAKE_CURRENT_SOURCE_DIR}/wifi_ip6_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net/wifi_ip6.c)
target_include_directories(wifi_ip6_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net)
target_compile_options(wifi_ip6_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME wifi_ip6_test COMMAND wifi_ip6_test)

# The LoRa task's registry request queue (#310): order, one entry per id, the newest seq, a full queue
add_executable(lora_regq_test ${CMAKE_CURRENT_SOURCE_DIR}/lora_regq_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lora/lora_regq.c)
target_include_directories(lora_regq_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lora)
target_compile_options(lora_regq_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME lora_regq_test COMMAND lora_regq_test)

add_executable(meshcore_hdr_test
    ${CMAKE_CURRENT_SOURCE_DIR}/meshcore_hdr_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/meshcore_hdr.c
)

target_include_directories(meshcore_hdr_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)

# Radio noise can pass the CRC: prove the parser never reads past a packet
target_compile_options(meshcore_hdr_test PRIVATE
    -Wall
    -Wextra
    -Werror
    -fsanitize=address,undefined
    -fno-sanitize-recover=all
)
target_link_options(meshcore_hdr_test PRIVATE -fsanitize=address,undefined)

add_test(NAME meshcore_hdr_test COMMAND meshcore_hdr_test)

add_executable(lora_link_test
    ${CMAKE_CURRENT_SOURCE_DIR}/lora_link_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lora/lora_link.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/lora/lora_proto.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lora/thirdparty/tomlc17.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/why_io_libc.c
)

# why_io.h uses clang's nullability qualifiers
target_compile_definitions(lora_link_test PRIVATE _Nullable=)

target_include_directories(lora_link_test PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lora
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/lora
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared
)

# The shipped lora.toml must hold the built-in defaults
target_compile_definitions(lora_link_test PRIVATE SKEL_LORA_TOML="${CMAKE_CURRENT_SOURCE_DIR}/../firmware/lora.toml")

# Only our sources get the strict warnings; tomlc17 is third-party
set_source_files_properties(
    ${CMAKE_CURRENT_SOURCE_DIR}/lora_link_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lora/lora_link.c
    PROPERTIES COMPILE_OPTIONS "-Wall;-Wextra;-Werror"
)

target_link_libraries(lora_link_test PRIVATE m)

add_test(NAME lora_link_test COMMAND lora_link_test)
# tomlc17 leaks a malformed inline table (third-party, #212): that leak only is suppressed
set_tests_properties(lora_link_test PROPERTIES ENVIRONMENT
    "LSAN_OPTIONS=suppressions=${CMAKE_CURRENT_SOURCE_DIR}/lora_link_test.lsan.supp:print_suppressions=0")

add_executable(lora_irq_test
    ${CMAKE_CURRENT_SOURCE_DIR}/lora_irq_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../c6/main/lora_irq.c
)

target_include_directories(lora_irq_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../c6/main)

target_compile_options(lora_irq_test PRIVATE
    -Wall
    -Wextra
    -Werror
)

add_test(NAME lora_irq_test COMMAND lora_irq_test)

# RadioLib 8 port (#370): every region preset reaches the SX1262 as with 7.8.1
add_executable(lora_tune_test
    ${CMAKE_CURRENT_SOURCE_DIR}/lora_tune_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../c6/main/lora_tune.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../c6/main/lora_readback.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/lora/lora_proto.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/radio_presets.c
)

target_include_directories(lora_tune_test PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR}/../c6/main
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/lora
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh
)

target_compile_options(lora_tune_test PRIVATE
    -Wall
    -Wextra
    -Werror
)
target_link_libraries(lora_tune_test PRIVATE m)

add_test(NAME lora_tune_test COMMAND lora_tune_test)

add_executable(console_cmd_fw_test
    ${CMAKE_CURRENT_SOURCE_DIR}/console_cmd_fw_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console/console_cmd.c
)

# The lean firmware (#61) builds the same splitter with its own prefix
target_compile_definitions(console_cmd_fw_test PRIVATE "CONSOLE_CMD_PREFIX=\"fw \"")

target_compile_options(console_cmd_fw_test PRIVATE
    -Wall
    -Wextra
    -Werror
)

target_include_directories(console_cmd_fw_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
add_test(NAME console_cmd_fw_test COMMAND console_cmd_fw_test)

# One console_exec run's output and its secret lines (#123)
add_executable(console_capture_test
    ${CMAKE_CURRENT_SOURCE_DIR}/console_capture_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console/console_capture.c
)
target_include_directories(console_capture_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_options(console_capture_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME console_capture_test COMMAND console_capture_test)

# The assets image format (#22); the packer builds the test image from host_tests/vectors/assets/
find_package(Python3 REQUIRED COMPONENTS Interpreter)
add_executable(assets_fmt_test
    ${CMAKE_CURRENT_SOURCE_DIR}/assets_fmt_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/assets/assets_fmt.c
)

target_include_directories(assets_fmt_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/assets)

target_compile_options(assets_fmt_test PRIVATE
    -Wall
    -Wextra
    -Werror
)

add_test(NAME assets_pack COMMAND ${Python3_EXECUTABLE} ${CMAKE_CURRENT_SOURCE_DIR}/../tools/pack_assets.py
    ${CMAKE_CURRENT_SOURCE_DIR}/vectors/assets ${CMAKE_CURRENT_BINARY_DIR}/assets_test.bin)
add_test(NAME assets_fmt_test COMMAND assets_fmt_test ${CMAKE_CURRENT_BINARY_DIR}/assets_test.bin)
set_tests_properties(assets_fmt_test PROPERTIES DEPENDS assets_pack)

# The flash host's serial logger picks the badge's CH340 after a re-enumeration (#115)
add_test(NAME serial_log_test COMMAND ${Python3_EXECUTABLE} ${CMAKE_CURRENT_SOURCE_DIR}/serial_log_test.py)

# Lichen's generated fonts cover the text the badge shows (#16)
add_executable(font_cover_test ${CMAKE_CURRENT_SOURCE_DIR}/font_cover_test.c)
target_compile_options(font_cover_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME font_cover_test COMMAND font_cover_test ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/assets/fonts)

add_executable(c6_paths_test
    ${CMAKE_CURRENT_SOURCE_DIR}/c6_paths_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/c6link/c6_paths.c
)

target_include_directories(c6_paths_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/c6link)

target_compile_options(c6_paths_test PRIVATE
    -Wall
    -Wextra
    -Werror
)

add_test(NAME c6_paths_test COMMAND c6_paths_test)

add_executable(ota_path_test
    ${CMAKE_CURRENT_SOURCE_DIR}/ota_path_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota/ota_path.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota/ota_proto.c
)

target_include_directories(ota_path_test PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/sdcard
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/storage
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api
)

target_compile_options(ota_path_test PRIVATE
    -Wall
    -Wextra
    -Werror
)

add_test(NAME ota_path_test COMMAND ota_path_test)

add_executable(ota_valid_test
    ${CMAKE_CURRENT_SOURCE_DIR}/ota_valid_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota/ota_valid.c
)

target_include_directories(ota_valid_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota)

target_compile_options(ota_valid_test PRIVATE
    -Wall
    -Wextra
    -Werror
)

add_test(NAME ota_valid_test COMMAND ota_valid_test)

# #595: whether a boot installs the P4 image in the SD card's update folder (D1), and its .sha256 text
add_executable(sd_update_policy_test
    ${CMAKE_CURRENT_SOURCE_DIR}/sd_update_policy_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota/sd_update_policy.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota/ota_valid.c
)
target_include_directories(sd_update_policy_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota)
target_compile_options(sd_update_policy_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME sd_update_policy_test COMMAND sd_update_policy_test)

add_executable(restart_gate_test
    ${CMAKE_CURRENT_SOURCE_DIR}/restart_gate_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota/ota_valid.c
)

target_include_directories(restart_gate_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota)

target_compile_options(restart_gate_test PRIVATE
    -Wall
    -Wextra
    -Werror
)

add_test(NAME restart_gate_test COMMAND restart_gate_test)

add_executable(kbd_map_test
    ${CMAKE_CURRENT_SOURCE_DIR}/kbd_map_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/kbd_map.c
)

target_include_directories(kbd_map_test PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board
)

target_compile_options(kbd_map_test PRIVATE
    -Wall
    -Wextra
    -Werror
)

add_test(NAME kbd_map_test COMMAND kbd_map_test)

add_executable(tca8418_mask_test
    ${CMAKE_CURRENT_SOURCE_DIR}/tca8418_mask_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/esp_tca8418/tca8418_mask.c
)
target_include_directories(tca8418_mask_test PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/esp_tca8418/include
)
target_compile_options(tca8418_mask_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME tca8418_mask_test COMMAND tca8418_mask_test)

# MeshCore's protocol code with rweather's Crypto and our Arduino shim, as the lean firmware builds it (#61)
set(MESHCORE_DIR ${CMAKE_CURRENT_SOURCE_DIR}/../meshcore)
set(CRYPTO_DIR ${CMAKE_CURRENT_SOURCE_DIR}/../third_party/arduinolibs/libraries/Crypto)
file(GLOB ED25519_SOURCES ${MESHCORE_DIR}/lib/ed25519/*.c)
# The stored identity's check at load (#80): MeshCore's Ed25519 code alone, built as is (third party: no -Werror)
add_library(ed25519_host STATIC ${ED25519_SOURCES})
target_include_directories(ed25519_host SYSTEM PUBLIC ${MESHCORE_DIR}/lib/ed25519)
target_compile_options(ed25519_host PRIVATE -w)
add_executable(mesh_ident_test ${CMAKE_CURRENT_SOURCE_DIR}/mesh_ident_test.c
                               ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_ident.c)
target_include_directories(mesh_ident_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_ident_test PRIVATE -Wall -Wextra -Werror)
target_link_libraries(mesh_ident_test ed25519_host)
add_test(NAME mesh_ident_test COMMAND mesh_ident_test)
add_library(meshcore_host STATIC
    ${MESHCORE_DIR}/src/Dispatcher.cpp
    ${MESHCORE_DIR}/src/Mesh.cpp
    ${MESHCORE_DIR}/src/Packet.cpp
    ${MESHCORE_DIR}/src/Identity.cpp
    ${MESHCORE_DIR}/src/Utils.cpp
    ${MESHCORE_DIR}/src/helpers/BaseChatMesh.cpp
    ${MESHCORE_DIR}/src/helpers/AdvertDataHelpers.cpp
    ${MESHCORE_DIR}/src/helpers/TxtDataHelpers.cpp
    ${MESHCORE_DIR}/src/helpers/StaticPoolPacketManager.cpp
    ${ED25519_SOURCES}
    ${CRYPTO_DIR}/AES128.cpp
    ${CRYPTO_DIR}/AESCommon.cpp
    ${CRYPTO_DIR}/SHA256.cpp
    ${CRYPTO_DIR}/SHA512.cpp
    ${CRYPTO_DIR}/Ed25519.cpp
    ${CRYPTO_DIR}/Curve25519.cpp
    ${CRYPTO_DIR}/BigNumberUtil.cpp
    ${CRYPTO_DIR}/Crypto.cpp
    ${CRYPTO_DIR}/Hash.cpp
    ${CRYPTO_DIR}/BlockCipher.cpp
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/arduino_shim/arduino_shim.cpp
)
target_include_directories(meshcore_host SYSTEM PUBLIC
    ${MESHCORE_DIR}/src
    ${MESHCORE_DIR}/lib/ed25519
    ${CRYPTO_DIR}
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/arduino_shim
    ${CMAKE_CURRENT_SOURCE_DIR}/../third_party/base64/src
)
# As the badge's MeshCore companion builds (meshcore/variants/why2025_badge); they size classes, so PUBLIC
target_compile_definitions(meshcore_host PUBLIC MAX_CONTACTS=350 MAX_GROUP_CHANNELS=40)
# Third-party code: built as is, without our strict warnings
target_compile_options(meshcore_host PRIVATE -w)

add_executable(meshcore_decode_test ${CMAKE_CURRENT_SOURCE_DIR}/meshcore_decode_test.cpp)
target_link_libraries(meshcore_decode_test PRIVATE meshcore_host)
target_compile_options(meshcore_decode_test PRIVATE -Wall -Wextra -Wno-unused-parameter)
add_test(NAME meshcore_decode_test COMMAND meshcore_decode_test ${CMAKE_CURRENT_SOURCE_DIR}/vectors/meshcore_rx.txt)

# Not a test: regenerates vectors/meshcore_rx.txt (synthetic packets, see the file's header)
add_executable(make_vectors ${CMAKE_CURRENT_SOURCE_DIR}/make_vectors.cpp)
target_link_libraries(make_vectors PRIVATE meshcore_host)
target_compile_options(make_vectors PRIVATE -Wall -Wextra -Wno-unused-parameter)

add_executable(mesh_store_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mesh_store_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_store.c
)
target_include_directories(mesh_store_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_store_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_store_test COMMAND mesh_store_test)

add_executable(mesh_hist_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mesh_hist_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_hist.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_hist_boot.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_hist_crypto.cpp
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_hist_selftest.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_store.c
    # the heard time end to end (#389): the outbox, the sync, the store and the label
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_outbox.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_chat.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_frame.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/channel_input.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_format.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/list_filter.c
)
target_include_directories(mesh_hist_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh
                           ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
# The journal's encryption (#98) uses rweather's Crypto (SHA-256, AES-128) as MeshCore builds it
target_link_libraries(mesh_hist_test PRIVATE meshcore_host)
target_compile_options(mesh_hist_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_hist_test COMMAND mesh_hist_test)

add_executable(lora_airtime_test
    ${CMAKE_CURRENT_SOURCE_DIR}/lora_airtime_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/lora_airtime.c
)
target_include_directories(lora_airtime_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(lora_airtime_test PRIVATE -Wall -Wextra -Werror)
target_link_libraries(lora_airtime_test PRIVATE m)
add_test(NAME lora_airtime_test COMMAND lora_airtime_test)

add_executable(mesh_format_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mesh_format_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_format.c
)
target_include_directories(mesh_format_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_format_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_format_test COMMAND mesh_format_test)

add_executable(mesh_applied_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mesh_applied_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_applied.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_format.c
)
target_include_directories(mesh_applied_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_applied_test PRIVATE -Wall -Wextra -Werror)
target_link_libraries(mesh_applied_test PRIVATE m)
add_test(NAME mesh_applied_test COMMAND mesh_applied_test)

add_executable(mesh_contact_fmt_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mesh_contact_fmt_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_contact_fmt.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_format.c
)
target_include_directories(mesh_contact_fmt_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_contact_fmt_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_contact_fmt_test COMMAND mesh_contact_fmt_test)

add_executable(mesh_frame_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mesh_frame_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_frame.c
)
target_include_directories(mesh_frame_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_frame_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_frame_test COMMAND mesh_frame_test)

add_executable(mesh_outbox_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mesh_outbox_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_outbox.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_frame.c
)
target_include_directories(mesh_outbox_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_outbox_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_outbox_test COMMAND mesh_outbox_test)

add_executable(mesh_trace_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mesh_trace_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_trace.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_frame.c
)
target_include_directories(mesh_trace_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_trace_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_trace_test COMMAND mesh_trace_test)

add_executable(mesh_remote_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mesh_remote_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_remote.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_rset.c
)
target_include_directories(mesh_remote_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_remote_test PRIVATE -Wall -Wextra -Werror)
target_link_libraries(mesh_remote_test PRIVATE m)
add_test(NAME mesh_remote_test COMMAND mesh_remote_test)

add_executable(mesh_rset_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mesh_rset_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_rset.c
)
target_include_directories(mesh_rset_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_rset_test PRIVATE -Wall -Wextra -Werror)
target_link_libraries(mesh_rset_test PRIVATE m)
add_test(NAME mesh_rset_test COMMAND mesh_rset_test)

add_executable(radio_presets_test
    ${CMAKE_CURRENT_SOURCE_DIR}/radio_presets_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/radio_presets.c
)
target_include_directories(radio_presets_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(radio_presets_test PRIVATE -Wall -Wextra -Werror)
target_link_libraries(radio_presets_test PRIVATE m)
add_test(NAME radio_presets_test COMMAND radio_presets_test)

# MeshCore's console command tables (#208): names, argument rules and order of "fw mesh" and its siblings
add_executable(mesh_cmd_table_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mesh_cmd_table_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_cmd_table.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console/console_sub.c
)
target_include_directories(mesh_cmd_table_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_options(mesh_cmd_table_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_cmd_table_test COMMAND mesh_cmd_table_test)
# The same table as a developer image builds it (#455): the "ident simulate" row and its help branch
add_executable(mesh_cmd_table_dev_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mesh_cmd_table_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_cmd_table.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console/console_sub.c
)
target_include_directories(mesh_cmd_table_dev_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_options(mesh_cmd_table_dev_test PRIVATE -Wall -Wextra -Werror)
target_compile_definitions(mesh_cmd_table_dev_test PRIVATE CONFIG_LICHEN_DEV_COMMANDS=1)
add_test(NAME mesh_cmd_table_dev_test COMMAND mesh_cmd_table_dev_test)

add_executable(list_filter_test
    ${CMAKE_CURRENT_SOURCE_DIR}/list_filter_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/list_filter.c
)
target_include_directories(list_filter_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(list_filter_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME list_filter_test COMMAND list_filter_test)

add_executable(radio_filter_test
    ${CMAKE_CURRENT_SOURCE_DIR}/radio_filter_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/radio_filter.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/radio_presets.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/list_filter.c
)
target_include_directories(radio_filter_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh
                           ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(radio_filter_test PRIVATE -Wall -Wextra -Werror)
target_link_libraries(radio_filter_test PRIVATE m)
add_test(NAME radio_filter_test COMMAND radio_filter_test)

add_executable(radio_confirm_test
    ${CMAKE_CURRENT_SOURCE_DIR}/radio_confirm_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/radio_confirm.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/radio_presets.c
)
target_include_directories(radio_confirm_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(radio_confirm_test PRIVATE -Wall -Wextra -Werror)
target_link_libraries(radio_confirm_test PRIVATE m)
add_test(NAME radio_confirm_test COMMAND radio_confirm_test)

add_executable(channel_input_test
    ${CMAKE_CURRENT_SOURCE_DIR}/channel_input_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/channel_input.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_format.c
)
target_include_directories(channel_input_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(channel_input_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME channel_input_test COMMAND channel_input_test)

# #451: which key a channel name may carry; the hash is the journal's (rweather's SHA-256 on the host)
add_executable(channel_key_test
    ${CMAKE_CURRENT_SOURCE_DIR}/channel_key_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/channel_key.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/channel_input.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_format.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_hist_crypto.cpp
)
target_include_directories(channel_key_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_link_libraries(channel_key_test PRIVATE meshcore_host)
target_compile_options(channel_key_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME channel_key_test COMMAND channel_key_test)

add_executable(mesh_share_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mesh_share_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_share.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_contact_fmt.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_format.c
)
target_include_directories(mesh_share_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_share_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_share_test COMMAND mesh_share_test)

add_executable(mesh_chat_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mesh_chat_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_chat.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_frame.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/channel_input.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_format.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_store.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/list_filter.c
)
target_include_directories(mesh_chat_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh
                           ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(mesh_chat_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_chat_test COMMAND mesh_chat_test)

add_executable(mesh_chat_target_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mesh_chat_target_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_chat_target.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_store.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/channel_input.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_format.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_frame.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/list_filter.c
)
target_include_directories(mesh_chat_target_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh
                           ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(mesh_chat_target_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_chat_target_test COMMAND mesh_chat_target_test)

add_executable(mesh_notify_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mesh_notify_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_notify.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_store.c
)
target_include_directories(mesh_notify_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_notify_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_notify_test COMMAND mesh_notify_test)

add_executable(mesh_tile_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mesh_tile_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_tile.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_store.c
)
target_include_directories(mesh_tile_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_tile_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_tile_test COMMAND mesh_tile_test)

add_executable(advert_limit_test ${CMAKE_CURRENT_SOURCE_DIR}/advert_limit_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/advert_limit.c)
target_include_directories(advert_limit_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(advert_limit_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME advert_limit_test COMMAND advert_limit_test)

add_executable(mesh_advtab_test ${CMAKE_CURRENT_SOURCE_DIR}/mesh_advtab_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_advtab.c)
target_include_directories(mesh_advtab_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_advtab_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_advtab_test COMMAND mesh_advtab_test)

add_executable(mesh_ctab_test ${CMAKE_CURRENT_SOURCE_DIR}/mesh_ctab_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_ctab.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_hist_crypto.cpp)
target_include_directories(mesh_ctab_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
# The card file's encryption (#472) uses the journal's primitives: rweather's Crypto on the host
target_link_libraries(mesh_ctab_test PRIVATE meshcore_host)
target_compile_options(mesh_ctab_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_ctab_test COMMAND mesh_ctab_test)

add_executable(mesh_advert_cfg_test ${CMAKE_CURRENT_SOURCE_DIR}/mesh_advert_cfg_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_advert_cfg.c)
target_include_directories(mesh_advert_cfg_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_advert_cfg_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_advert_cfg_test COMMAND mesh_advert_cfg_test)

add_executable(mesh_scope_test ${CMAKE_CURRENT_SOURCE_DIR}/mesh_scope_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_scope.c)
target_include_directories(mesh_scope_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_scope_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_scope_test COMMAND mesh_scope_test)

# The console's on-air allow list (#289): the decision, the origins that may change it, its limits and saved text
add_executable(mesh_onair_test ${CMAKE_CURRENT_SOURCE_DIR}/mesh_onair_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_onair.c)
target_include_directories(mesh_onair_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_options(mesh_onair_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_onair_test COMMAND mesh_onair_test)

add_executable(mesh_grid_test ${CMAKE_CURRENT_SOURCE_DIR}/mesh_grid_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_grid.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_advert_cfg.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/home_layout.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/tile_order.c)
target_include_directories(mesh_grid_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(mesh_grid_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_grid_test COMMAND mesh_grid_test)
add_executable(mesh_run_test ${CMAKE_CURRENT_SOURCE_DIR}/mesh_run_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_run.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/key_cause.c)
target_include_directories(mesh_run_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(mesh_run_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_run_test COMMAND mesh_run_test)
add_executable(mesh_health_test ${CMAKE_CURRENT_SOURCE_DIR}/mesh_health_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_health.c)
target_include_directories(mesh_health_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_health_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_health_test COMMAND mesh_health_test)
add_executable(mesh_airlog_test ${CMAKE_CURRENT_SOURCE_DIR}/mesh_airlog_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_airlog.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_health.c)
target_include_directories(mesh_airlog_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_airlog_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_airlog_test COMMAND mesh_airlog_test)
add_executable(mesh_signal_test ${CMAKE_CURRENT_SOURCE_DIR}/mesh_signal_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_signal.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_health.c)
target_include_directories(mesh_signal_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_signal_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_signal_test COMMAND mesh_signal_test)
add_executable(mesh_discover_test ${CMAKE_CURRENT_SOURCE_DIR}/mesh_discover_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_discover.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_format.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_health.c)
target_include_directories(mesh_discover_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_discover_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_discover_test COMMAND mesh_discover_test)
add_executable(mesh_radar_test ${CMAKE_CURRENT_SOURCE_DIR}/mesh_radar_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_radar.c)
target_include_directories(mesh_radar_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_radar_test PRIVATE -Wall -Wextra -Werror)
target_link_libraries(mesh_radar_test PRIVATE m)
add_test(NAME mesh_radar_test COMMAND mesh_radar_test)

add_executable(crash_log_test
    ${CMAKE_CURRENT_SOURCE_DIR}/crash_log_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/crash/crash_log.c
)
target_include_directories(crash_log_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/crash)
target_compile_options(crash_log_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME crash_log_test COMMAND crash_log_test)

add_executable(restart_log_test
    ${CMAKE_CURRENT_SOURCE_DIR}/restart_log_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console/restart_log.c
)
target_include_directories(restart_log_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_options(restart_log_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME restart_log_test COMMAND restart_log_test)

add_executable(boot_steps_test
    ${CMAKE_CURRENT_SOURCE_DIR}/boot_steps_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot/boot_steps.c
)
target_include_directories(boot_steps_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot)
target_compile_options(boot_steps_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME boot_steps_test COMMAND boot_steps_test)

add_executable(log_clean_test
    ${CMAKE_CURRENT_SOURCE_DIR}/log_clean_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot/log_clean.c
)
target_include_directories(log_clean_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot)
target_compile_options(log_clean_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME log_clean_test COMMAND log_clean_test)

add_executable(fs_shim_test
    ${CMAKE_CURRENT_SOURCE_DIR}/fs_shim_test.cpp
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/arduino_shim/fs_shim.cpp
)
target_include_directories(fs_shim_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../shared/arduino_shim)
target_compile_options(fs_shim_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME fs_shim_test COMMAND fs_shim_test)

add_executable(cayenne_lpp_test ${CMAKE_CURRENT_SOURCE_DIR}/cayenne_lpp_test.cpp)
target_include_directories(cayenne_lpp_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../shared/arduino_shim)
target_compile_options(cayenne_lpp_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME cayenne_lpp_test COMMAND cayenne_lpp_test)

# MeshCore's companion (examples/companion_radio) on the badge target (#65). Its own copy of the MeshCore sources:
# the limits below size MeshCore's classes, so they must match in every file of one program.
add_library(meshcore_companion_host STATIC
    ${MESHCORE_DIR}/src/Dispatcher.cpp
    ${MESHCORE_DIR}/src/Mesh.cpp
    ${MESHCORE_DIR}/src/Packet.cpp
    ${MESHCORE_DIR}/src/Identity.cpp
    ${MESHCORE_DIR}/src/Utils.cpp
    ${MESHCORE_DIR}/src/helpers/BaseChatMesh.cpp
    ${MESHCORE_DIR}/src/helpers/AdvertDataHelpers.cpp
    ${MESHCORE_DIR}/src/helpers/TxtDataHelpers.cpp
    ${MESHCORE_DIR}/src/helpers/StaticPoolPacketManager.cpp
    ${MESHCORE_DIR}/src/helpers/IdentityStore.cpp
    ${MESHCORE_DIR}/src/helpers/ConfigSerializer.cpp
    ${MESHCORE_DIR}/src/helpers/DynamicConfigSerializer.cpp
    ${MESHCORE_DIR}/src/helpers/CommonRadioPrefs.cpp
    ${MESHCORE_DIR}/src/helpers/CommonGpsPrefs.cpp
    ${MESHCORE_DIR}/src/helpers/TransportKeyStore.cpp
    ${MESHCORE_DIR}/src/helpers/RegionMap.cpp
    ${MESHCORE_DIR}/examples/companion_radio/MyMesh.cpp
    ${MESHCORE_DIR}/examples/companion_radio/DataStore.cpp
    ${ED25519_SOURCES}
    ${CRYPTO_DIR}/AES128.cpp
    ${CRYPTO_DIR}/AESCommon.cpp
    ${CRYPTO_DIR}/SHA256.cpp
    ${CRYPTO_DIR}/SHA512.cpp
    ${CRYPTO_DIR}/Ed25519.cpp
    ${CRYPTO_DIR}/Curve25519.cpp
    ${CRYPTO_DIR}/BigNumberUtil.cpp
    ${CRYPTO_DIR}/Crypto.cpp
    ${CRYPTO_DIR}/Hash.cpp
    ${CRYPTO_DIR}/BlockCipher.cpp
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/arduino_shim/arduino_shim.cpp
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/arduino_shim/fs_shim.cpp
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/arduino_shim/location_shim.cpp
)
# stubs first: shared/arduino_shim/nvs_flash.h only declares nvs_flash_erase (the firmware renames and defines it), so
# it must not win over the host stub's inline definition; which header won depended on the generator
target_include_directories(meshcore_companion_host SYSTEM BEFORE PUBLIC
    ${CMAKE_CURRENT_SOURCE_DIR}/stubs
    ${MESHCORE_DIR}/src
    ${MESHCORE_DIR}/examples/companion_radio
    ${MESHCORE_DIR}/lib/ed25519
    ${CRYPTO_DIR}
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/arduino_shim
    ${CMAKE_CURRENT_SOURCE_DIR}/../third_party/base64/src
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/companion
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_clock
)
target_compile_definitions(meshcore_companion_host PUBLIC MAX_CONTACTS=1000 MAX_GROUP_CHANNELS=40
                           OFFLINE_QUEUE_SIZE=256)
# ESP32 picks the fs::FS file system in IdentityStore.h (and SPIFFS in DataStore); only the files that include it get
# it, because elsewhere it would switch rweather Crypto to the ESP32's hardware AES
set(COMPANION_ESP32_SRCS ${MESHCORE_DIR}/src/helpers/IdentityStore.cpp ${MESHCORE_DIR}/src/helpers/RegionMap.cpp
    ${MESHCORE_DIR}/src/helpers/TransportKeyStore.cpp ${MESHCORE_DIR}/examples/companion_radio/MyMesh.cpp
    ${MESHCORE_DIR}/examples/companion_radio/DataStore.cpp ${CMAKE_CURRENT_SOURCE_DIR}/companion_test.cpp)
set_source_files_properties(${COMPANION_ESP32_SRCS} ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_link.cpp PROPERTIES COMPILE_DEFINITIONS ESP32)
target_compile_options(meshcore_companion_host PRIVATE -w)

# target.h's BadgeRtc asks lichen_clock whether the clock is set
execute_process(COMMAND git log -1 --format=%ct WORKING_DIRECTORY ${CMAKE_CURRENT_SOURCE_DIR}
                OUTPUT_VARIABLE HOST_BUILD_EPOCH OUTPUT_STRIP_TRAILING_WHITESPACE)
set(LICHEN_CLOCK_SRCS ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_clock/clock_check.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_clock/clock_keep.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_clock/lichen_clock.c)
set_source_files_properties(${LICHEN_CLOCK_SRCS} PROPERTIES COMPILE_DEFINITIONS LICHEN_BUILD_EPOCH=${HOST_BUILD_EPOCH}LL)
add_executable(companion_test ${CMAKE_CURRENT_SOURCE_DIR}/companion_test.cpp ${LICHEN_CLOCK_SRCS}
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/radio_presets.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_format.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_frame.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_outbox.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/channel_input.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/advert_limit.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_advtab.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_advert_cfg.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_scope.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_trace.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_remote.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_rset.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_contact_fmt.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_link.cpp
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_onair.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_ident.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/channel_key.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_hist_crypto.cpp)
target_link_libraries(companion_test PRIVATE meshcore_companion_host)
target_include_directories(companion_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_options(companion_test PRIVATE -Wall -Wextra -Wno-unused-parameter)
add_test(NAME companion_test COMMAND companion_test ${CMAKE_CURRENT_SOURCE_DIR}/vectors/meshcore_rx.txt)

add_executable(lora_tx_test
    ${CMAKE_CURRENT_SOURCE_DIR}/lora_tx_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lora/lora_tx.c
)
target_include_directories(lora_tx_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lora
                           ${CMAKE_CURRENT_SOURCE_DIR}/../shared/lora)
target_compile_options(lora_tx_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME lora_tx_test COMMAND lora_tx_test)

add_executable(lora_owner_test
    ${CMAKE_CURRENT_SOURCE_DIR}/lora_owner_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lora/lora_owner.c
)
target_include_directories(lora_owner_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lora)
target_compile_options(lora_owner_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME lora_owner_test COMMAND lora_owner_test)

add_executable(lora_switch_test
    ${CMAKE_CURRENT_SOURCE_DIR}/lora_switch_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lora/lora_switch.c
)
target_include_directories(lora_switch_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lora)
target_compile_options(lora_switch_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME lora_switch_test COMMAND lora_switch_test)

add_executable(nav_test
    ${CMAKE_CURRENT_SOURCE_DIR}/nav_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/nav.c
)
target_include_directories(nav_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(nav_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME nav_test COMMAND nav_test)

add_executable(screen_ids_test ${CMAKE_CURRENT_SOURCE_DIR}/screen_ids_test.c)
target_include_directories(screen_ids_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(screen_ids_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME screen_ids_test COMMAND screen_ids_test)

add_executable(mc_first_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mc_first_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mc_first.c
)
target_include_directories(mc_first_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mc_first_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mc_first_test COMMAND mc_first_test)

add_executable(ui_keys_test
    ${CMAKE_CURRENT_SOURCE_DIR}/ui_keys_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/ui_keys.c
)
target_include_directories(ui_keys_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(ui_keys_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME ui_keys_test COMMAND ui_keys_test)

add_executable(wifi_focus_test
    ${CMAKE_CURRENT_SOURCE_DIR}/wifi_focus_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/wifi_focus.c
)
target_include_directories(wifi_focus_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(wifi_focus_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME wifi_focus_test COMMAND wifi_focus_test)

add_executable(ui_overflow_test
    ${CMAKE_CURRENT_SOURCE_DIR}/ui_overflow_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/ui_overflow.c
)
target_include_directories(ui_overflow_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(ui_overflow_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME ui_overflow_test COMMAND ui_overflow_test)

add_executable(setup_state_test
    ${CMAKE_CURRENT_SOURCE_DIR}/setup_state_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/setup_state.c
)
target_include_directories(setup_state_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(setup_state_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME setup_state_test COMMAND setup_state_test)

add_executable(app_ns_test
    ${CMAKE_CURRENT_SOURCE_DIR}/app_ns_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_ns.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_secret.c
)
target_include_directories(app_ns_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(app_ns_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME app_ns_test COMMAND app_ns_test)

# The apps' secrets class (#288): the declared prefix, the stored name, out of backup groups and keep lists
add_executable(app_secret_test ${CMAKE_CURRENT_SOURCE_DIR}/app_secret_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_secret.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_ns.c)
target_include_directories(app_secret_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(app_secret_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME app_secret_test COMMAND app_secret_test)

# The app settings gate over a fake NVS (#288): the plain calls refuse a secret, app_secret_* the declaring app only
add_executable(lichen_settings_test ${CMAKE_CURRENT_SOURCE_DIR}/lichen_settings_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/lichen_settings.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_secret.c)
target_include_directories(lichen_settings_test BEFORE PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/stubs/lichen_settings
    ${CMAKE_CURRENT_SOURCE_DIR}/stubs_lvgl)
target_include_directories(lichen_settings_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os)
target_compile_options(lichen_settings_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME lichen_settings_test COMMAND lichen_settings_test)

# The one-time move of plain secrets into the class (#288): injected failures, a power cut after every write and erase
add_executable(app_secret_move_test ${CMAKE_CURRENT_SOURCE_DIR}/app_secret_move_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/app_secret_move.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_secret.c)
target_include_directories(app_secret_move_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(app_secret_move_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME app_secret_move_test COMMAND app_secret_move_test)

# lichen_task_start's bookkeeping and lichen_alloc's per-app accounting (#181)
foreach(book task_book mem_book)
    add_executable(${book}_test
        ${CMAKE_CURRENT_SOURCE_DIR}/${book}_test.c
        ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/${book}.c
    )
    target_include_directories(${book}_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
    target_compile_options(${book}_test PRIVATE -Wall -Wextra -Werror)
    add_test(NAME ${book}_test COMMAND ${book}_test)
endforeach()

add_executable(badge_table_test
    ${CMAKE_CURRENT_SOURCE_DIR}/badge_table_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/badge_table.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_ns.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_secret.c
)
target_include_directories(badge_table_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(badge_table_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME badge_table_test COMMAND badge_table_test)

add_executable(boot_text_test
    ${CMAKE_CURRENT_SOURCE_DIR}/boot_text_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot/boot_text.c
)
target_include_directories(boot_text_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot)
target_compile_options(boot_text_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME boot_text_test COMMAND boot_text_test)

add_executable(update_status_test
    ${CMAKE_CURRENT_SOURCE_DIR}/update_status_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/update_status.c
)
target_include_directories(update_status_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell
                           ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota)
target_compile_options(update_status_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME update_status_test COMMAND update_status_test)

add_executable(update_mode_test
    ${CMAKE_CURRENT_SOURCE_DIR}/update_mode_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/update_mode.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/update_status.c
)
target_include_directories(update_mode_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(update_mode_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME update_mode_test COMMAND update_mode_test)

add_executable(home_layout_test
    ${CMAKE_CURRENT_SOURCE_DIR}/home_layout_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/home_layout.c
)
target_include_directories(home_layout_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(home_layout_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME home_layout_test COMMAND home_layout_test)

add_executable(remote_ctl_test
    ${CMAKE_CURRENT_SOURCE_DIR}/remote_ctl_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/remote_ctl.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/hold_exit.c
)
target_include_directories(remote_ctl_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(remote_ctl_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME remote_ctl_test COMMAND remote_ctl_test)

add_executable(disp_state_test
    ${CMAKE_CURRENT_SOURCE_DIR}/disp_state_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/disp_state_fmt.c
)
target_include_directories(disp_state_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os)
target_compile_options(disp_state_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME disp_state_test COMMAND disp_state_test)

add_executable(test_card_layout_test
    ${CMAKE_CURRENT_SOURCE_DIR}/test_card_layout_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/test_card_layout.c
)
target_include_directories(test_card_layout_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(test_card_layout_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME test_card_layout_test COMMAND test_card_layout_test)

add_executable(hold_exit_test
    ${CMAKE_CURRENT_SOURCE_DIR}/hold_exit_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/hold_exit.c
)
target_include_directories(hold_exit_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(hold_exit_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME hold_exit_test COMMAND hold_exit_test)

add_executable(lock_combo_test
    ${CMAKE_CURRENT_SOURCE_DIR}/lock_combo_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/lock_combo.c
)
target_include_directories(lock_combo_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(lock_combo_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME lock_combo_test COMMAND lock_combo_test)

add_executable(dev_tap_test
    ${CMAKE_CURRENT_SOURCE_DIR}/dev_tap_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/dev_tap.c
)
target_include_directories(dev_tap_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(dev_tap_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME dev_tap_test COMMAND dev_tap_test)
# #488: the same with the developer image's bench-open switch: injected Enters count
add_executable(dev_tap_bench_test
    ${CMAKE_CURRENT_SOURCE_DIR}/dev_tap_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/dev_tap.c
)
target_include_directories(dev_tap_bench_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(dev_tap_bench_test PRIVATE -Wall -Wextra -Werror)
target_compile_definitions(dev_tap_bench_test PRIVATE CONFIG_LICHEN_BENCH_OPEN=1)
add_test(NAME dev_tap_bench_test COMMAND dev_tap_bench_test)

# #488: whether the boot combo sees a key as injected, with and without the bench-open switch
foreach(t factory_combo_key_test factory_combo_key_bench_test)
    add_executable(${t} ${CMAKE_CURRENT_SOURCE_DIR}/factory_combo_key_test.c)
    target_include_directories(${t} PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
    target_compile_options(${t} PRIVATE -Wall -Wextra -Werror)
    add_test(NAME ${t} COMMAND ${t})
endforeach()
target_compile_definitions(factory_combo_key_bench_test PRIVATE CONFIG_LICHEN_BENCH_OPEN=1)

add_executable(saver_layout_test
    ${CMAKE_CURRENT_SOURCE_DIR}/saver_layout_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/saver_layout.c
)
target_include_directories(saver_layout_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(saver_layout_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME saver_layout_test COMMAND saver_layout_test)

add_executable(station_clock_test
    ${CMAKE_CURRENT_SOURCE_DIR}/station_clock_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/station_clock.c
)
target_include_directories(station_clock_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(station_clock_test PRIVATE -Wall -Wextra -Werror)
target_link_libraries(station_clock_test PRIVATE m)
add_test(NAME station_clock_test COMMAND station_clock_test)

add_executable(dialog_countdown_test
    ${CMAKE_CURRENT_SOURCE_DIR}/dialog_countdown_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/dialog_countdown.c
)
target_include_directories(dialog_countdown_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(dialog_countdown_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME dialog_countdown_test COMMAND dialog_countdown_test)

add_executable(key_matrix_test
    ${CMAKE_CURRENT_SOURCE_DIR}/key_matrix_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/key_matrix.c
)
target_include_directories(key_matrix_test PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board
)
target_compile_options(key_matrix_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME key_matrix_test COMMAND key_matrix_test)

add_executable(shortcut_test
    ${CMAKE_CURRENT_SOURCE_DIR}/shortcut_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/shortcut.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/raw_owner.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/ui_keys.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/key_matrix.c
)
target_include_directories(shortcut_test PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console
)
target_compile_options(shortcut_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME shortcut_test COMMAND shortcut_test)

# Who holds the raw keys and the Keyboard-test mark (#534)
add_executable(raw_owner_test
    ${CMAKE_CURRENT_SOURCE_DIR}/raw_owner_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/raw_owner.c
)
target_include_directories(raw_owner_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_options(raw_owner_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME raw_owner_test COMMAND raw_owner_test)


add_executable(calc_eval_test
    ${CMAKE_CURRENT_SOURCE_DIR}/calc_eval_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_apps/calc_eval.c
)
target_include_directories(calc_eval_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_apps)
target_compile_options(calc_eval_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME calc_eval_test COMMAND calc_eval_test)

add_executable(calc_units_test
    ${CMAKE_CURRENT_SOURCE_DIR}/calc_units_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_apps/calc_units.c
)
target_include_directories(calc_units_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_apps)
target_compile_options(calc_units_test PRIVATE -Wall -Wextra -Werror)
target_link_libraries(calc_units_test PRIVATE m)
add_test(NAME calc_units_test COMMAND calc_units_test)

add_executable(timer_calc_test
    ${CMAKE_CURRENT_SOURCE_DIR}/timer_calc_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_apps/timer_calc.c
)
target_include_directories(timer_calc_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_apps)
target_compile_options(timer_calc_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME timer_calc_test COMMAND timer_calc_test)

add_executable(tz_table_test
    ${CMAKE_CURRENT_SOURCE_DIR}/tz_table_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/tz_table.c
)
target_include_directories(tz_table_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(tz_table_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME tz_table_test COMMAND tz_table_test)

add_executable(clock_check_test
    ${CMAKE_CURRENT_SOURCE_DIR}/clock_check_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_clock/clock_check.c
)
target_include_directories(clock_check_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_clock)
target_compile_options(clock_check_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME clock_check_test COMMAND clock_check_test)

# Slew vs step and the boot's carried-vs-saved choice (#326)
add_executable(clock_keep_test
    ${CMAKE_CURRENT_SOURCE_DIR}/clock_keep_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_clock/clock_keep.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_clock/clock_check.c
)
target_include_directories(clock_keep_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_clock)
target_compile_options(clock_keep_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME clock_keep_test COMMAND clock_keep_test)

# lichen_clock's apply path (#326 review): its weak clock_host_* hooks replaced by the test's
add_executable(clock_apply_test ${CMAKE_CURRENT_SOURCE_DIR}/clock_apply_test.c ${LICHEN_CLOCK_SRCS})
target_include_directories(clock_apply_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_clock)
target_compile_options(clock_apply_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME clock_apply_test COMMAND clock_apply_test)

add_executable(clock_local_test
    ${CMAKE_CURRENT_SOURCE_DIR}/clock_local_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_clock/clock_local.c
)
target_include_directories(clock_local_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_clock)
target_compile_options(clock_local_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME clock_local_test COMMAND clock_local_test)

# The shell's view of the clock, Wi-Fi and boot progress goes through lichen_sys_pure_view.c (#244): every host test that
# builds one of those shell files links it with the pure code behind it.
set(SYS_VIEW_SRCS
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/lichen_sys_pure_view.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_clock/clock_check.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_clock/clock_local.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net/wifi_list.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net/wifi_saved.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net/wifi_analyser.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net/wifi_eap.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot/boot_text.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot/boot_steps.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot/log_clean.c
    ${CMAKE_CURRENT_SOURCE_DIR}/stubs/nvs_stub.c)
set(SYS_VIEW_INCS
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_clock ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_mdns ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)

add_executable(lichen_sys_pure_view_test ${CMAKE_CURRENT_SOURCE_DIR}/lichen_sys_pure_view_test.c ${SYS_VIEW_SRCS})
target_include_directories(lichen_sys_pure_view_test BEFORE PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/stubs)
target_include_directories(lichen_sys_pure_view_test PRIVATE ${SYS_VIEW_INCS})
target_compile_options(lichen_sys_pure_view_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME lichen_sys_pure_view_test COMMAND lichen_sys_pure_view_test)

add_executable(time_fields_test
    ${CMAKE_CURRENT_SOURCE_DIR}/time_fields_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/time_fields.c
    ${SYS_VIEW_SRCS}
)
target_include_directories(time_fields_test BEFORE PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/stubs)
target_include_directories(time_fields_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell ${SYS_VIEW_INCS})
target_compile_options(time_fields_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME time_fields_test COMMAND time_fields_test)

add_executable(wifi_eap_form_test
    ${CMAKE_CURRENT_SOURCE_DIR}/wifi_eap_form_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/wifi_eap_form.c
    ${SYS_VIEW_SRCS}
)
target_include_directories(wifi_eap_form_test BEFORE PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/stubs)
target_include_directories(wifi_eap_form_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell ${SYS_VIEW_INCS})
target_compile_options(wifi_eap_form_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME wifi_eap_form_test COMMAND wifi_eap_form_test)

add_executable(wifi_list_test
    ${CMAKE_CURRENT_SOURCE_DIR}/wifi_list_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net/wifi_list.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net/wifi_saved.c
    ${CMAKE_CURRENT_SOURCE_DIR}/stubs/nvs_stub.c
)
target_include_directories(wifi_list_test BEFORE PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/stubs)
target_include_directories(wifi_list_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net
                           ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_options(wifi_list_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME wifi_list_test COMMAND wifi_list_test)

add_executable(link_state_test
    ${CMAKE_CURRENT_SOURCE_DIR}/link_state_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/link_state.c
    ${SYS_VIEW_SRCS}
)
target_include_directories(link_state_test BEFORE PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/stubs)
target_include_directories(link_state_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell ${SYS_VIEW_INCS})
target_compile_options(link_state_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME link_state_test COMMAND link_state_test)

add_executable(lora_activity_test ${CMAKE_CURRENT_SOURCE_DIR}/lora_activity_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/lora_activity.c)
target_include_directories(lora_activity_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(lora_activity_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME lora_activity_test COMMAND lora_activity_test)

add_executable(wifi_cred_test
    ${CMAKE_CURRENT_SOURCE_DIR}/wifi_cred_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net/wifi_list.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net/wifi_saved.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/settings_secret.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/settings_fail.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/settings_secret_keys.c
    ${CMAKE_CURRENT_SOURCE_DIR}/stubs/nvs_stub.c
)
target_include_directories(wifi_cred_test BEFORE PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/stubs)
target_include_directories(wifi_cred_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net
                           ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os
                           ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_options(wifi_cred_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME wifi_cred_test COMMAND wifi_cred_test)

add_executable(wifi_saved_test
    ${CMAKE_CURRENT_SOURCE_DIR}/wifi_saved_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net/wifi_saved.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net/wifi_list.c
    ${CMAKE_CURRENT_SOURCE_DIR}/stubs/nvs_stub.c
)
target_include_directories(wifi_saved_test BEFORE PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/stubs)
target_include_directories(wifi_saved_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net
                           ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_options(wifi_saved_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME wifi_saved_test COMMAND wifi_saved_test)

add_executable(wifi_eap_test
    ${CMAKE_CURRENT_SOURCE_DIR}/wifi_eap_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net/wifi_eap.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net/wifi_saved.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net/wifi_list.c
    ${CMAKE_CURRENT_SOURCE_DIR}/stubs/nvs_stub.c
)
target_include_directories(wifi_eap_test BEFORE PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/stubs)
target_include_directories(wifi_eap_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net
                           ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_options(wifi_eap_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME wifi_eap_test COMMAND wifi_eap_test)

add_executable(wifi_analyser_test
    ${CMAKE_CURRENT_SOURCE_DIR}/wifi_analyser_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net/wifi_analyser.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net/wifi_list.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net/wifi_saved.c
    ${CMAKE_CURRENT_SOURCE_DIR}/stubs/nvs_stub.c
)
target_include_directories(wifi_analyser_test BEFORE PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/stubs)
target_include_directories(wifi_analyser_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net
                           ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_options(wifi_analyser_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME wifi_analyser_test COMMAND wifi_analyser_test)

add_executable(wifi_join_test
    ${CMAKE_CURRENT_SOURCE_DIR}/wifi_join_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net/wifi_join.c
)
target_include_directories(wifi_join_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net)
target_compile_options(wifi_join_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME wifi_join_test COMMAND wifi_join_test)

add_executable(wifi_req_test
    ${CMAKE_CURRENT_SOURCE_DIR}/wifi_req_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net/wifi_req.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net/wifi_join.c
)
target_include_directories(wifi_req_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net)
target_compile_options(wifi_req_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME wifi_req_test COMMAND wifi_req_test)

add_executable(wifi_count_test
    ${CMAKE_CURRENT_SOURCE_DIR}/wifi_count_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net/wifi_count.c
)
target_include_directories(wifi_count_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net)
target_compile_options(wifi_count_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME wifi_count_test COMMAND wifi_count_test)

add_executable(wifi_text_test
    ${CMAKE_CURRENT_SOURCE_DIR}/wifi_text_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net/wifi_text.c
)
target_include_directories(wifi_text_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net)
target_compile_options(wifi_text_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME wifi_text_test COMMAND wifi_text_test)

add_executable(wifi_cmd_test
    ${CMAKE_CURRENT_SOURCE_DIR}/wifi_cmd_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net/wifi_cmd.c
)
target_include_directories(wifi_cmd_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net)
target_compile_options(wifi_cmd_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME wifi_cmd_test COMMAND wifi_cmd_test)

add_executable(ui_text_test
    ${CMAKE_CURRENT_SOURCE_DIR}/ui_text_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/ui_text.c
)
target_include_directories(ui_text_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(ui_text_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME ui_text_test COMMAND ui_text_test)

add_executable(scroll_anchor_test
    ${CMAKE_CURRENT_SOURCE_DIR}/scroll_anchor_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/scroll_anchor.c
)
target_include_directories(scroll_anchor_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(scroll_anchor_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME scroll_anchor_test COMMAND scroll_anchor_test)

add_executable(radio_state_test
    ${CMAKE_CURRENT_SOURCE_DIR}/radio_state_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/radio_state.c
)
target_include_directories(radio_state_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(radio_state_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME radio_state_test COMMAND radio_state_test)

add_executable(bt_sync_test
    ${CMAKE_CURRENT_SOURCE_DIR}/bt_sync_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/bt_sync.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/reg_proxy.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/reg_cmd.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/reg/reg.c
)
target_include_directories(bt_sync_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/reg)
target_compile_options(bt_sync_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME bt_sync_test COMMAND bt_sync_test)

add_executable(shot_blend_test
    ${CMAKE_CURRENT_SOURCE_DIR}/shot_blend_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/shot_blend.c
)
target_include_directories(shot_blend_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(shot_blend_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME shot_blend_test COMMAND shot_blend_test)

add_executable(log_ring_test
    ${CMAKE_CURRENT_SOURCE_DIR}/log_ring_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/log_ring.c
)
target_include_directories(log_ring_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(log_ring_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME log_ring_test COMMAND log_ring_test)

add_executable(console_model_test
    ${CMAKE_CURRENT_SOURCE_DIR}/console_model_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/console_model.c
)
target_include_directories(console_model_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(console_model_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME console_model_test COMMAND console_model_test)

add_executable(ota_bmp_test
    ${CMAKE_CURRENT_SOURCE_DIR}/ota_bmp_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota/ota_bmp.c
)
target_include_directories(ota_bmp_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota)
target_compile_options(ota_bmp_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME ota_bmp_test COMMAND ota_bmp_test)

add_executable(ota_rle_test
    ${CMAKE_CURRENT_SOURCE_DIR}/ota_rle_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota/ota_rle.c
)
target_include_directories(ota_rle_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota)
target_compile_options(ota_rle_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME ota_rle_test COMMAND ota_rle_test)

add_executable(hosted_link_test
    ${CMAKE_CURRENT_SOURCE_DIR}/hosted_link_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../esp_hosted/host/mcu/eh_host_mcu_transport/src/eh_host_mcu_transport_state.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../esp_hosted/host/features/eh_host_feat_rpc/src/eh_host_feat_rpc_slice.c
)
target_include_directories(hosted_link_test PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR}/../esp_hosted/host/mcu/eh_host_mcu_transport/include
    ${CMAKE_CURRENT_SOURCE_DIR}/../esp_hosted/host/features/eh_host_feat_rpc/src)
target_compile_options(hosted_link_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME hosted_link_test COMMAND hosted_link_test)

# The fixed Wi-Fi frame pools of the esp_hosted SDIO host (#260)
add_executable(frame_pool_test
    ${CMAKE_CURRENT_SOURCE_DIR}/frame_pool_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../esp_hosted/host/mcu/eh_host_mcu_transport/src/eh_frame_pool_core.c
)
target_include_directories(frame_pool_test PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR}/../esp_hosted/host/mcu/eh_host_mcu_transport/src
    ${CMAKE_CURRENT_SOURCE_DIR}/../esp_hosted/host/compat/include)
target_compile_options(frame_pool_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME frame_pool_test COMMAND frame_pool_test)

add_executable(sd_policy_test
    ${CMAKE_CURRENT_SOURCE_DIR}/sd_policy_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/sdcard/sd_policy.c
)
target_include_directories(sd_policy_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/sdcard)
target_compile_options(sd_policy_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME sd_policy_test COMMAND sd_policy_test)

add_executable(sd_bounce_test
    ${CMAKE_CURRENT_SOURCE_DIR}/sd_bounce_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/sdcard/sd_bounce.c
)
target_include_directories(sd_bounce_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/sdcard)
target_compile_options(sd_bounce_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME sd_bounce_test COMMAND sd_bounce_test)

add_executable(flash_chunk_test
    ${CMAKE_CURRENT_SOURCE_DIR}/flash_chunk_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/assets/flash_chunk.c
)
target_include_directories(flash_chunk_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/assets)
target_compile_options(flash_chunk_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME flash_chunk_test COMMAND flash_chunk_test)

# The one hex text helper and the one bounded string copy (#445); the tests of the files that call them link this
add_library(lichen_text STATIC ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/lichen_hex.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/lichen_str.c)
target_include_directories(lichen_text PUBLIC ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
foreach(t lichen_hex lichen_str)
    add_executable(${t}_test ${CMAKE_CURRENT_SOURCE_DIR}/${t}_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/${t}.c)
    target_include_directories(${t}_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
    target_compile_options(${t}_test PRIVATE -Wall -Wextra -Werror)
    add_test(NAME ${t}_test COMMAND ${t}_test)
endforeach()

add_executable(fs_path_test
    ${CMAKE_CURRENT_SOURCE_DIR}/fs_path_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/fs_path.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_ns.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_secret.c
)
target_include_directories(fs_path_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(fs_path_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME fs_path_test COMMAND fs_path_test)

# The app contexts behind lichen_ctx_t (#230 E1a): slot + generation, the OS slot, refusals and their rate limit
add_executable(app_ctx_test
    ${CMAKE_CURRENT_SOURCE_DIR}/app_ctx_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_ctx.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/gate_app.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_ns.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_secret.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/fs_path.c
)
target_include_directories(app_ctx_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(app_ctx_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME app_ctx_test COMMAND app_ctx_test)

# LVGL event and timer callbacks run as the context that registered them (#349, ui_cb.c over the real app_ctx.c):
# entered and restored exactly, nested, a callback that frees its own record, no allocation on the call path
add_executable(ui_cb_test
    ${CMAKE_CURRENT_SOURCE_DIR}/ui_cb_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/ui_cb.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_ctx.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/gate_app.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_ns.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_secret.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/fs_path.c
)
target_include_directories(ui_cb_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(ui_cb_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME ui_cb_test COMMAND ui_cb_test)

# The run-time capability check (#229, app_caps.c): an undeclared capability refuses, the OS and SYSTEM pass, the log
# is rate-limited
add_executable(caps_test
    ${CMAKE_CURRENT_SOURCE_DIR}/caps_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_caps.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_ctx.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/gate_app.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_ns.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_secret.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/fs_path.c
)
target_include_directories(caps_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(caps_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME caps_test COMMAND caps_test)

# The gate's context check before the memory and task books (#230 E1b): refusals book nothing, the trampoline's owner
add_executable(gate_book_test
    ${CMAKE_CURRENT_SOURCE_DIR}/gate_book_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/gate_book.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/mem_book.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/task_book.c
)
target_include_directories(gate_book_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(gate_book_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME gate_book_test COMMAND gate_book_test)

# The gate's context check for settings, files, badges and notices (#230 E1c): refusals resolve to nothing, the notice source follows the ctx
add_executable(gate_app_test
    ${CMAKE_CURRENT_SOURCE_DIR}/gate_app_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/gate_app.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_ns.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_secret.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/fs_path.c
)
target_include_directories(gate_app_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(gate_app_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME gate_app_test COMMAND gate_app_test)

add_executable(sd_settings_model_test ${CMAKE_CURRENT_SOURCE_DIR}/sd_settings_model_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/sd_settings_model.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/lichen_sys_pure.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/sdcard/sd_policy.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot/factory_plan.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota/ota_autooff.c)
target_include_directories(sd_settings_model_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/sdcard ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota)
target_compile_options(sd_settings_model_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME sd_settings_model_test COMMAND sd_settings_model_test)

# The gate's storage / update / factory calls over the components' pure functions (#227)
add_executable(lichen_sys_pure_test ${CMAKE_CURRENT_SOURCE_DIR}/lichen_sys_pure_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/lichen_sys_pure.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/sdcard/sd_policy.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot/factory_plan.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota/ota_autooff.c)
target_include_directories(lichen_sys_pure_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/sdcard ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/ota ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/storage)
target_compile_options(lichen_sys_pure_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME lichen_sys_pure_test COMMAND lichen_sys_pure_test)

add_executable(files_model_test ${CMAKE_CURRENT_SOURCE_DIR}/files_model_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/files_model.c)
target_include_directories(files_model_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(files_model_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME files_model_test COMMAND files_model_test)

add_executable(files_ops_test ${CMAKE_CURRENT_SOURCE_DIR}/files_ops_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/files_ops.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/files_model.c ${CMAKE_CURRENT_SOURCE_DIR}/walk_pace_host.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console/walk_slice.c)
target_include_directories(files_ops_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_definitions(files_ops_test PRIVATE FILES_HOST_TEST)
target_compile_options(files_ops_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME files_ops_test COMMAND files_ops_test)

# #443: the same file built as on the badge (no FILES_HOST_TEST)
add_executable(files_real_path_test ${CMAKE_CURRENT_SOURCE_DIR}/files_real_path_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/files_model.c ${CMAKE_CURRENT_SOURCE_DIR}/walk_pace_host.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console/walk_slice.c)
target_include_directories(files_real_path_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_options(files_real_path_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME files_real_path_test COMMAND files_real_path_test)

add_executable(weather_series_test
    ${CMAKE_CURRENT_SOURCE_DIR}/weather_series_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_apps/weather_series.c
)
target_include_directories(weather_series_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_apps)
target_compile_options(weather_series_test PRIVATE -Wall -Wextra -Werror)
target_link_libraries(weather_series_test PRIVATE m)
add_test(NAME weather_series_test COMMAND weather_series_test)
add_executable(qr_payload_test ${CMAKE_CURRENT_SOURCE_DIR}/qr_payload_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/qr_payload.c)
target_include_directories(qr_payload_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(qr_payload_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME qr_payload_test COMMAND qr_payload_test)

add_executable(notes_model_test ${CMAKE_CURRENT_SOURCE_DIR}/notes_model_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_apps/notes_model.c)
target_include_directories(notes_model_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_apps)
target_compile_options(notes_model_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME notes_model_test COMMAND notes_model_test)

add_executable(notes_store_test ${CMAKE_CURRENT_SOURCE_DIR}/notes_store_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_apps/notes_store.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_apps/notes_model.c)
target_include_directories(notes_store_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_apps)
target_compile_definitions(notes_store_test PRIVATE NOTES_HOST_TEST)
target_compile_options(notes_store_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME notes_store_test COMMAND notes_store_test)

add_executable(sensors_format_test
    ${CMAKE_CURRENT_SOURCE_DIR}/sensors_format_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/sensors/sensors_format.c
)
target_include_directories(sensors_format_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/sensors)
target_compile_options(sensors_format_test PRIVATE -Wall -Wextra -Werror)
target_link_libraries(sensors_format_test PRIVATE m)
add_test(NAME sensors_format_test COMMAND sensors_format_test)

add_executable(settings_backup_test ${CMAKE_CURRENT_SOURCE_DIR}/settings_backup_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/settings_backup.c)
target_include_directories(settings_backup_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(settings_backup_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME settings_backup_test COMMAND settings_backup_test)

# The backup file's swap (#453): a failure injected at every step of a save leaves a readable valid copy
add_executable(settings_backup_swap_test ${CMAKE_CURRENT_SOURCE_DIR}/settings_backup_swap_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/settings_backup_swap.c)
target_include_directories(settings_backup_swap_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(settings_backup_swap_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME settings_backup_swap_test COMMAND settings_backup_swap_test)

# The `fw c6log` duration argument (#458)
add_executable(c6_log_arg_test ${CMAKE_CURRENT_SOURCE_DIR}/c6_log_arg_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/c6link/c6_log_arg.c)
target_include_directories(c6_log_arg_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/c6link)
target_compile_options(c6_log_arg_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME c6_log_arg_test COMMAND c6_log_arg_test)

add_executable(crashlog_fmt_test ${CMAKE_CURRENT_SOURCE_DIR}/crashlog_fmt_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/crashlog_fmt.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/crash/crash_log.c)
target_include_directories(crashlog_fmt_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/crash)
target_compile_options(crashlog_fmt_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME crashlog_fmt_test COMMAND crashlog_fmt_test)

add_executable(notify_ring_test ${CMAKE_CURRENT_SOURCE_DIR}/notify_ring_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_notify/notify_ring.c)
target_include_directories(notify_ring_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_notify
                           ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(notify_ring_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME notify_ring_test COMMAND notify_ring_test)

add_executable(notify_rate_test ${CMAKE_CURRENT_SOURCE_DIR}/notify_rate_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_notify/notify_rate.c)
target_include_directories(notify_rate_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_notify)
target_compile_options(notify_rate_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME notify_rate_test COMMAND notify_rate_test)

add_executable(notify_mute_test ${CMAKE_CURRENT_SOURCE_DIR}/notify_mute_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_notify/notify_mute.c)
target_include_directories(notify_mute_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_notify)
target_compile_options(notify_mute_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME notify_mute_test COMMAND notify_mute_test)

add_executable(led_pattern_test ${CMAKE_CURRENT_SOURCE_DIR}/led_pattern_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_led/led_pattern.c)
target_include_directories(led_pattern_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_led)
target_compile_options(led_pattern_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME led_pattern_test COMMAND led_pattern_test)

add_executable(haptics_pattern_test ${CMAKE_CURRENT_SOURCE_DIR}/haptics_pattern_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_haptics/haptics_pattern.c)
target_include_directories(haptics_pattern_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_haptics)
target_compile_options(haptics_pattern_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME haptics_pattern_test COMMAND haptics_pattern_test)

add_executable(led_setting_test ${CMAKE_CURRENT_SOURCE_DIR}/led_setting_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_led/led_setting.c)
target_include_directories(led_setting_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_led ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_options(led_setting_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME led_setting_test COMMAND led_setting_test)

add_executable(haptics_setting_test ${CMAKE_CURRENT_SOURCE_DIR}/haptics_setting_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_haptics/haptics_setting.c)
target_include_directories(haptics_setting_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_haptics ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_options(haptics_setting_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME haptics_setting_test COMMAND haptics_setting_test)

add_executable(notify_store_test ${CMAKE_CURRENT_SOURCE_DIR}/notify_store_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_notify/notify_store.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_notify/notify_mute.c)
target_include_directories(notify_store_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_notify ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_options(notify_store_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME notify_store_test COMMAND notify_store_test)

add_executable(notify_view_test ${CMAKE_CURRENT_SOURCE_DIR}/notify_view_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/notify_view.c)
target_include_directories(notify_view_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(notify_view_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME notify_view_test COMMAND notify_view_test)

add_executable(sb_layout_test ${CMAKE_CURRENT_SOURCE_DIR}/sb_layout_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/sb_layout.c)
target_include_directories(sb_layout_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(sb_layout_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME sb_layout_test COMMAND sb_layout_test)

add_executable(sys_notice_rules_test ${CMAKE_CURRENT_SOURCE_DIR}/sys_notice_rules_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/sys_notice_rules.c)
target_include_directories(sys_notice_rules_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os)
target_compile_options(sys_notice_rules_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME sys_notice_rules_test COMMAND sys_notice_rules_test)

add_executable(thermal_rules_test ${CMAKE_CURRENT_SOURCE_DIR}/thermal_rules_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/thermal_rules.c)
target_include_directories(thermal_rules_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os
                           ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(thermal_rules_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME thermal_rules_test COMMAND thermal_rules_test)

add_executable(factory_plan_test ${CMAKE_CURRENT_SOURCE_DIR}/factory_plan_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot/factory_plan.c)
target_include_directories(factory_plan_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot)
target_compile_options(factory_plan_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME factory_plan_test COMMAND factory_plan_test)

# MeshCore's app record, pinned against the literals the OS used to carry (#230 E1d)
add_executable(meshcore_app_record_test ${CMAKE_CURRENT_SOURCE_DIR}/meshcore_app_record_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/meshcore_app_record.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_ns.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_secret.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot/factory_plan.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/files_model.c)
target_include_directories(meshcore_app_record_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(meshcore_app_record_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME meshcore_app_record_test COMMAND meshcore_app_record_test)

# The settings' secrets class (#235): out of the backup table and the factory reset's keep list
add_executable(settings_secret_test ${CMAKE_CURRENT_SOURCE_DIR}/settings_secret_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/settings_secret_keys.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/settings_backup.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot/factory_plan.c)
target_include_directories(settings_secret_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os
                           ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_net
                           ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api
                           ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot)
target_compile_options(settings_secret_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME settings_secret_test COMMAND settings_secret_test)

# The notification service's state and feedback pushes to the drivers below it (#245)
set(NPT_FW ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components)
add_executable(notify_push_test ${CMAKE_CURRENT_SOURCE_DIR}/notify_push_test.c ${NPT_FW}/lichen_notify/notify_push.c)
target_include_directories(notify_push_test PRIVATE ${NPT_FW}/lichen_notify ${NPT_FW}/lichen_api ${NPT_FW}/fw_console
                           ${CMAKE_CURRENT_SOURCE_DIR}/stubs_lvgl) # lichen_notify.h takes a lichen_ctx_t (lichen_app.h)
target_compile_options(notify_push_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME notify_push_test COMMAND notify_push_test)

# The update server's bound settings and Wi-Fi switch, with their unbound defaults (#245)
# /info's hw object (#321): the JSON builder over the registry's cached status texts
add_executable(ota_hw_test ${CMAKE_CURRENT_SOURCE_DIR}/ota_hw_test.c ${NPT_FW}/ota/ota_hw.c)
target_include_directories(ota_hw_test PRIVATE ${NPT_FW}/ota)
target_compile_options(ota_hw_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME ota_hw_test COMMAND ota_hw_test)

add_executable(ota_os_test ${CMAKE_CURRENT_SOURCE_DIR}/ota_os_test.c ${NPT_FW}/ota/ota_os.c)
target_include_directories(ota_os_test PRIVATE ${NPT_FW}/ota)
target_compile_options(ota_os_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME ota_os_test COMMAND ota_os_test)

# lichen_os's wiring below the gate (#245): the LED's and the motor's notify hooks, the lower services' settings
add_executable(os_bind_test ${CMAKE_CURRENT_SOURCE_DIR}/os_bind_test.c ${NPT_FW}/lichen_os/os_bind.c ${NPT_FW}/ota/ota_os.c
    ${NPT_FW}/fw_console/nvs_fail.c)
target_include_directories(os_bind_test PRIVATE ${NPT_FW}/lichen_os ${NPT_FW}/lichen_api ${NPT_FW}/lichen_notify
                           ${NPT_FW}/lichen_boot ${NPT_FW}/lichen_haptics ${NPT_FW}/lichen_led ${NPT_FW}/lichen_clock
                           ${NPT_FW}/ota ${NPT_FW}/fw_console ${CMAKE_CURRENT_SOURCE_DIR}/stubs_lvgl)
target_compile_options(os_bind_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME os_bind_test COMMAND os_bind_test)

# fw_console/nvs_fail.c (#325): the early-boot NVS writers' failure report, kept until lichen_os binds its sink
add_executable(nvs_fail_test ${CMAKE_CURRENT_SOURCE_DIR}/nvs_fail_test.c ${NPT_FW}/fw_console/nvs_fail.c)
target_include_directories(nvs_fail_test PRIVATE ${NPT_FW}/fw_console)
target_compile_options(nvs_fail_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME nvs_fail_test COMMAND nvs_fail_test)

# settings_store.c over the NVS stub (#235): the plain calls refuse a secret, settings_bind_net's store keeps them apart
set(SST_FW ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components)
add_executable(settings_store_test ${CMAKE_CURRENT_SOURCE_DIR}/settings_store_test.c
    ${SST_FW}/lichen_os/settings_store.c ${SST_FW}/lichen_os/settings_secret.c ${SST_FW}/lichen_os/settings_fail.c ${SST_FW}/lichen_os/settings_secret_keys.c
    ${SST_FW}/lichen_net/wifi_list.c ${SST_FW}/lichen_net/wifi_saved.c ${CMAKE_CURRENT_SOURCE_DIR}/stubs/nvs_stub.c)
target_include_directories(settings_store_test BEFORE PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/stubs/settings_store
                           ${CMAKE_CURRENT_SOURCE_DIR}/stubs)
target_include_directories(settings_store_test PRIVATE ${SST_FW}/lichen_os ${SST_FW}/lichen_api ${SST_FW}/lichen_net ${SST_FW}/fw_console
                           ${SST_FW}/board ${SST_FW}/sensors ${SST_FW}/lichen_haptics ${SST_FW}/lichen_led ${SST_FW}/lichen_notify)
target_compile_options(settings_store_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME settings_store_test COMMAND settings_store_test)

add_executable(release_notes_test
    ${CMAKE_CURRENT_SOURCE_DIR}/release_notes_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/release_notes.c
)
target_include_directories(release_notes_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(release_notes_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME release_notes_test COMMAND release_notes_test)

add_executable(nvs_image_test ${CMAKE_CURRENT_SOURCE_DIR}/nvs_image_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_nvs/nvs_image.c)
target_include_directories(nvs_image_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_nvs)
target_compile_options(nvs_image_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME nvs_image_test COMMAND nvs_image_test)

# The UI service's call queue, hand-over, lock-owner bookkeeping and hit table (#225), threaded
find_package(Threads REQUIRED)
add_executable(ui_call_queue_test ${CMAKE_CURRENT_SOURCE_DIR}/ui_call_queue_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/ui_call_queue.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/ui_lock_owner.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/ui_lock_hits.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/key_cause.c)
target_include_directories(ui_call_queue_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
set_target_properties(ui_call_queue_test PROPERTIES C_STANDARD 11)
target_compile_options(ui_call_queue_test PRIVATE -Wall -Wextra -Werror)
target_link_libraries(ui_call_queue_test PRIVATE Threads::Threads)
add_test(NAME ui_call_queue_test COMMAND ui_call_queue_test)

# The raw key hook table (#251): remove waits for a hook call in flight, threaded
add_executable(raw_hooks_test ${CMAKE_CURRENT_SOURCE_DIR}/raw_hooks_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/raw_hooks.c)
target_include_directories(raw_hooks_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
set_target_properties(raw_hooks_test PROPERTIES C_STANDARD 11)
target_compile_options(raw_hooks_test PRIVATE -Wall -Wextra -Werror)
target_link_libraries(raw_hooks_test PRIVATE Threads::Threads)
add_test(NAME raw_hooks_test COMMAND raw_hooks_test)

# Key origin (#391): only the TCA8418 is a hand; injected keys, "phys" ones too, are not
add_executable(key_origin_test ${CMAKE_CURRENT_SOURCE_DIR}/key_origin_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/key_origin.c)
target_include_directories(key_origin_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board)
target_compile_options(key_origin_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME key_origin_test COMMAND key_origin_test)

# An app's lifecycle (#231, app_life.c): every transition, the refused ones, stop(reason) with its deadline (in time,
# refused, late, a second caller, a hook that hangs, the clock wrapping), safe mode's FAULTED, OPEN versus SUSPENDED
add_executable(app_life_test ${CMAKE_CURRENT_SOURCE_DIR}/app_life_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_life.c)
target_include_directories(app_life_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(app_life_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME app_life_test COMMAND app_life_test)

# lichen_timer's book (#231, timer_book.c): handles never reused, stale and made-up ones refused, full book, an app's
# timers found by its context for its stop
add_executable(timer_book_test ${CMAKE_CURRENT_SOURCE_DIR}/timer_book_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/timer_book.c)
target_include_directories(timer_book_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(timer_book_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME timer_book_test COMMAND timer_book_test)

# Settings > Apps (#233): an app's data directories, their size and Clear data, on a temp directory
add_executable(app_data_fs_test
    ${CMAKE_CURRENT_SOURCE_DIR}/app_data_fs_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/lichen_sys_data_fs.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/fs_path.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_ns.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_secret.c
    ${CMAKE_CURRENT_SOURCE_DIR}/walk_pace_host.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console/walk_slice.c
)
target_include_directories(app_data_fs_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_options(app_data_fs_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME app_data_fs_test COMMAND app_data_fs_test)

# Settings > Apps (#233): the page's rows per app, the Background switch's state and its texts
add_executable(app_page_model_test
    ${CMAKE_CURRENT_SOURCE_DIR}/app_page_model_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/app_page_model.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/ui_text.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_life.c
)
target_include_directories(app_page_model_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(app_page_model_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME app_page_model_test COMMAND app_page_model_test)

add_custom_target(run_tests
    COMMAND ${CMAKE_CTEST_COMMAND} --output-on-failure --verbose
    DEPENDS attention_policy_test mesh_hist_test assets_fmt_test font_cover_test c6_image_test ota_proto_test ota_pieces_test ota_sd_stream_test ota_inflate_test backlight_cmd_test backlight_level_test uart_lend_test console_cmd_test lora_proto_test reg_test meshcore_hdr_test lora_link_test lora_irq_test lora_tune_test console_cmd_fw_test c6_paths_test ota_path_test ota_valid_test restart_gate_test kbd_map_test tca8418_mask_test meshcore_decode_test mesh_store_test lora_airtime_test mesh_format_test mesh_frame_test mesh_outbox_test mesh_trace_test mesh_remote_test mesh_rset_test radio_presets_test mesh_cmd_table_test list_filter_test radio_filter_test radio_confirm_test channel_input_test channel_key_test mesh_chat_test mesh_tile_test mesh_notify_test crash_log_test restart_log_test boot_steps_test r16_hold_test log_clean_test fs_shim_test cayenne_lpp_test companion_test lora_tx_test lora_owner_test nav_test screen_ids_test home_layout_test badge_table_test hold_exit_test remote_ctl_test key_matrix_test tz_table_test clock_check_test clock_keep_test clock_apply_test clock_local_test time_fields_test wifi_list_test wifi_cred_test wifi_saved_test wifi_eap_test wifi_eap_form_test wifi_analyser_test wifi_join_test wifi_req_test wifi_text_test wifi_cmd_test setup_state_test mc_first_test ui_keys_test wifi_focus_test ui_overflow_test boot_text_test update_status_test update_mode_test link_state_test scroll_anchor_test ui_text_test shot_blend_test ota_bmp_test ota_rle_test log_ring_test console_model_test psram_pattern_test psram_rotation_test psram_tuning_test psram_speed_test psram_heap_test ui_perf_stats_test mem_fmt_test mem_diff_test walk_pace_test dma_low_test mem_window_test bench_calc_test stress_calc_test idle_policy_test lock_combo_test dev_tap_test saver_layout_test station_clock_test c6_watch_test dialog_countdown_test hosted_link_test sd_policy_test fs_path_test app_ctx_test ui_cb_test gate_book_test gate_app_test display_rot_test display_flip_test display_engine_test display_video_geom_test display_video_state_test display_video_band_test display_video_rules_test reg_disp_engine_test shortcut_test raw_owner_test psram_dma_test sd_bounce_test flash_chunk_test calc_eval_test calc_units_test timer_calc_test test_card_layout_test disp_state_test
    sd_settings_model_test about_dev_test mesh_chat_cmd_test
    lichen_sys_pure_test
    lichen_sys_pure_view_test
    files_model_test
    files_ops_test
    files_real_path_test
    radio_state_test
    bt_sync_test
    ui_call_queue_test
    raw_hooks_test
    key_origin_test
    app_life_test
    timer_book_test
    app_data_fs_test
    app_page_model_test
    mesh_contact_fmt_test
    advert_limit_test
    mesh_advtab_test
    mesh_ctab_test
    mesh_advert_cfg_test
    mesh_scope_test
    mesh_onair_test
    mesh_share_test
    mesh_grid_test
    mesh_run_test
    mesh_health_test
    mesh_airlog_test
    mesh_signal_test
    mesh_discover_test
    mesh_radar_test
    sensors_format_test
    weather_series_test
    thermal_rules_test
    crashlog_fmt_test
    settings_backup_test
    settings_backup_swap_test
    c6_log_arg_test
    lora_activity_test
    notify_ring_test
    notify_rate_test
    notify_mute_test
    notify_store_test
    led_setting_test
    haptics_setting_test
    led_pattern_test
    haptics_pattern_test
    notify_view_test
    sb_layout_test
    sys_notice_rules_test
    mesh_ident_test
    ota_autooff_test
    factory_plan_test
    meshcore_app_record_test
    settings_secret_test
    settings_store_test
    notify_push_test
    ota_os_test
    ota_hw_test
    os_bind_test
    nvs_fail_test
    psram_nvs_test
    release_notes_test
    qr_payload_test
    notes_model_test
    notes_store_test
    mesh_chat_target_test
    nvs_image_test
    reg_service_test
    reg_switch_test
    lora_regq_test
    pmp_fmt_test
    COMMENT "Running all host tests"
)

add_executable(mdns_name_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mdns_name_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_mdns/mdns_name.c
)
target_include_directories(mdns_name_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_mdns)
target_compile_options(mdns_name_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mdns_name_test COMMAND mdns_name_test)

add_executable(mesh_telem_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mesh_telem_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_telem.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_remote.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_rset.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_frame.c
)
target_include_directories(mesh_telem_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_telem_test PRIVATE -Wall -Wextra -Werror)
target_link_libraries(mesh_telem_test PRIVATE m)
add_test(NAME mesh_telem_test COMMAND mesh_telem_test)

# LoRa spectrum app (#161): sweep plan, graph scale, peak hold, texts
add_executable(lora_spectrum_test
    ${CMAKE_CURRENT_SOURCE_DIR}/lora_spectrum_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_apps/lora_spectrum.c
)
target_include_directories(lora_spectrum_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_apps)
target_compile_options(lora_spectrum_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME lora_spectrum_test COMMAND lora_spectrum_test)

# A grid's saved display order (#189): merge, parse, encode, move
add_executable(tile_order_test
    ${CMAKE_CURRENT_SOURCE_DIR}/tile_order_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/tile_order.c
)
target_include_directories(tile_order_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(tile_order_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME tile_order_test COMMAND tile_order_test)

# tools/elf_archive.sh: ELF archive for crash decoding (#194)
add_test(NAME elf_archive_test COMMAND bash ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/elf_archive_test.sh)
add_test(NAME badge_usage_test COMMAND bash ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/badge_usage_test.sh)
add_test(NAME new_app_test COMMAND bash ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/new_app_test.sh)
add_test(NAME badge_log_test COMMAND bash ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/badge_log_test.sh)
add_test(NAME badge_sd_route_test COMMAND bash ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/badge_sd_route_test.sh)
add_test(NAME guard_onair_test COMMAND bash ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/guard_onair_test.sh)
add_test(NAME guard_agent_test COMMAND bash ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/guard_agent_test.sh)
add_test(NAME agent_bench_test COMMAND bash ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/agent_bench_test.sh)
add_test(NAME v3_load_ram_test COMMAND python3 -I ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/v3_load_ram_test.py)
add_test(NAME load_ram_run_test COMMAND python3 -I ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/load_ram_run_test.py)
add_test(NAME check_release_image_test COMMAND bash ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/check_release_image_test.sh)
add_test(NAME build_plan_test COMMAND bash ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/build_plan_test.sh)
add_test(NAME badge_console_ctrl_test COMMAND bash ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/badge_console_ctrl_test.sh)
add_test(NAME gate_select_test COMMAND python3 -I ${CMAKE_CURRENT_SOURCE_DIR}/../tools/gate/test_select.py)
add_test(NAME gate_prepush_test COMMAND bash ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/gate_prepush_test.sh)
add_test(NAME gate_legacy_stamp_test COMMAND bash ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/gate_legacy_stamp_test.sh)
add_test(NAME gate_hook_e2e_test COMMAND bash ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/gate_hook_e2e_test.sh)
add_test(NAME gate_gitdir_test COMMAND bash ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/gate_gitdir_test.sh)
add_test(NAME gate_dirty_test COMMAND bash ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/gate_dirty_test.sh)
add_test(NAME gate_review_test COMMAND bash ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/gate_review_test.sh)
add_test(NAME gate_override_test COMMAND bash ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/gate_override_test.sh)

# Battery model (#11): V to percent, warn/off with dwell, MAX17048 decode, ADC divider
add_executable(battery_model_test
    ${CMAKE_CURRENT_SOURCE_DIR}/battery_model_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/battery/battery_model.c
)
target_include_directories(battery_model_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/battery)
target_compile_options(battery_model_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME battery_model_test COMMAND battery_model_test)

# Battery service decisions (#11): absent/present/stale/lost, register plausibility, no power-off unless enabled
add_executable(battery_svc_test
    ${CMAKE_CURRENT_SOURCE_DIR}/battery_svc_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/battery/battery_svc.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/battery/battery_model.c
)
target_include_directories(battery_svc_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/battery)
target_compile_options(battery_svc_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME battery_svc_test COMMAND battery_svc_test)

# Repeater status history (#168): the poll schedule (off by default, cap, stagger, backoff), the ring, graphs, setting
add_executable(mesh_rhist_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mesh_rhist_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_rhist.c
)
target_include_directories(mesh_rhist_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_rhist_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_rhist_test COMMAND mesh_rhist_test)
# Notification sounds (#67): tone patterns, volume curve, gating, rate limit, sample generator
add_executable(audio_pattern_test
    ${CMAKE_CURRENT_SOURCE_DIR}/audio_pattern_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_audio/audio_pattern.c
)
target_include_directories(audio_pattern_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_audio)
target_compile_options(audio_pattern_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME audio_pattern_test COMMAND audio_pattern_test)


# tools/check_standard.py: the code and resource standard gate's baseline compare, ratchet and size deltas (#202)
add_test(NAME check_standard_test COMMAND python3 -I ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/check_standard_test.py)
# NVS encryption (#116): the boot policy (the burned-key path never erases) and the OTA slots' image mark
add_executable(nvs_boot_policy_test ${CMAKE_CURRENT_SOURCE_DIR}/nvs_boot_policy_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_nvs/nvs_boot_policy.c)
target_include_directories(nvs_boot_policy_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_nvs)
target_compile_options(nvs_boot_policy_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME nvs_boot_policy_test COMMAND nvs_boot_policy_test)
add_executable(nvs_mark_test ${CMAKE_CURRENT_SOURCE_DIR}/nvs_mark_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_nvs/nvs_mark.c)
target_include_directories(nvs_mark_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_nvs)
target_compile_options(nvs_mark_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME nvs_mark_test COMMAND nvs_mark_test)

# 802.15.4 scanner protocol (#172): messages, MAC header parser on captured-style frames, dedupe, the old-C6 probe
add_executable(i154_proto_test
    ${CMAKE_CURRENT_SOURCE_DIR}/i154_proto_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/i154/i154_proto.c
)
target_include_directories(i154_proto_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../shared/i154)
target_compile_options(i154_proto_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME i154_proto_test COMMAND i154_proto_test)

# Two-chip contract (#234): peer-data ids, CONFIG bytes, IDENT compare
add_executable(two_chip_contract_test
    ${CMAKE_CURRENT_SOURCE_DIR}/two_chip_contract_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/lora/lora_proto.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/i154/i154_proto.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/c6link/c6_boot_policy.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/c6link/c6_paths.c
)
target_include_directories(two_chip_contract_test PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/lora
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/i154
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/reg
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/c6link
)
target_compile_options(two_chip_contract_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME two_chip_contract_test COMMAND two_chip_contract_test)

# tools/check_layers.py: the layer checker, rules A/B/C on fixture components and every ratchet state (#218)
add_test(NAME check_layers_test COMMAND python3 -I ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/check_layers_test.py)
add_test(NAME reserved_ids_test COMMAND python3 -I ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/reserved_ids_test.py)
# tools/check_rules.py: critical-section PSRAM, log level, task stack class, LVGL-in-task checks and their ratchet (#287)
add_test(NAME check_rules_test COMMAND python3 -I ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/check_rules_test.py)
# tools/soak_parse.py and soak_report.py: the fw soak parser and the expected-against-measured table (#424)
add_test(NAME soak_report_test COMMAND python3 -I ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/soak_report_test.py)
# tools/soak_census.py and soak_trend.py: the log census and the trend test of the soak report (#430)
add_test(NAME soak_census_test COMMAND python3 -I ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/soak_census_test.py)

# app_main's start order, the two-chip start rules (#210, #234)
add_executable(boot_order_test
    ${CMAKE_CURRENT_SOURCE_DIR}/boot_order_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/main/boot_order.c
)
target_include_directories(boot_order_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/main)
target_compile_options(boot_order_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME boot_order_test COMMAND boot_order_test)

# Which way a power off goes (#281, #292): the Power app, main's headless path, or nothing twice
add_executable(power_route_test
    ${CMAKE_CURRENT_SOURCE_DIR}/power_route_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/main/power_route.c
)
target_include_directories(power_route_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/main)
target_compile_options(power_route_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME power_route_test COMMAND power_route_test)

# The "fw soak" lines for the soak sampler (#409, #407): keys, order, sentinels, enum words, the longest line
add_executable(soak_line_test
    ${CMAKE_CURRENT_SOURCE_DIR}/soak_line_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/main/soak_line.c
)
target_include_directories(soak_line_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/main)
target_compile_options(soak_line_test PRIVATE -Wall -Wextra -Werror)
target_compile_definitions(soak_line_test PRIVATE
    PSRAM_SPEED_SRC="${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/psram_guard/psram_speed.c")
add_test(NAME soak_line_test COMMAND soak_line_test)

# The OS name on the boot screen and in About (#236)
add_executable(os_name_test
    ${CMAKE_CURRENT_SOURCE_DIR}/os_name_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/os_name.c
)
target_include_directories(os_name_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(os_name_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME os_name_test COMMAND os_name_test)

# The gate forwards lichen_ui.h / lichen_keys.h to the shell's table, with a defined answer before it is set (#221)
add_executable(ui_ops_test
    ${CMAKE_CURRENT_SOURCE_DIR}/ui_ops_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/lichen_ui_ops.c
)
target_include_directories(ui_ops_test PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR}/stubs_lvgl
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api
)
target_compile_options(ui_ops_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME ui_ops_test COMMAND ui_ops_test)

# The gate's widgets allocate through the OS's lichen_alloc table, charged to the ctx that built them (#296)
add_executable(gate_mem_test
    ${CMAKE_CURRENT_SOURCE_DIR}/gate_mem_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/gate_mem.c
)
target_include_directories(gate_mem_test PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR}/stubs_lvgl
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api
)
target_compile_options(gate_mem_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME gate_mem_test COMMAND gate_mem_test)

# Which dialogs a remote key may answer (#376, #182): every call site's label and title, unknown and NULL refused
add_executable(dialog_remote_policy_test
    ${CMAKE_CURRENT_SOURCE_DIR}/dialog_remote_policy_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/dialog_remote_policy.c
)
target_include_directories(dialog_remote_policy_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(dialog_remote_policy_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME dialog_remote_policy_test COMMAND dialog_remote_policy_test)
# #488: the same with the bench-open switch: the local DANGER rows allow, the kept ones refuse
add_executable(dialog_remote_policy_bench_test
    ${CMAKE_CURRENT_SOURCE_DIR}/dialog_remote_policy_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/dialog_remote_policy.c
)
target_include_directories(dialog_remote_policy_bench_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell)
target_compile_options(dialog_remote_policy_bench_test PRIVATE -Wall -Wextra -Werror)
target_compile_definitions(dialog_remote_policy_bench_test PRIVATE CONFIG_LICHEN_BENCH_OPEN=1)
add_test(NAME dialog_remote_policy_bench_test COMMAND dialog_remote_policy_bench_test)

# Developer mode (#373): debug commands run and show in fw help only while it is on; on only from the USB console
add_executable(dev_mode_test
    ${CMAKE_CURRENT_SOURCE_DIR}/dev_mode_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console/dev_mode.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console/console_sub.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot/factory_plan.c
)
target_include_directories(dev_mode_test PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot
)
target_compile_options(dev_mode_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME dev_mode_test COMMAND dev_mode_test)

# "fw sd cat" (#378): what it may read (roots, traversal, the deny list) and how it prints it
add_executable(sd_path_policy_test
    ${CMAKE_CURRENT_SOURCE_DIR}/sd_path_policy_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/sdcard/sd_path_policy.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/sdcard/sd_cat_fmt.c
)
target_include_directories(sd_path_policy_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/sdcard)
target_compile_options(sd_path_policy_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME sd_path_policy_test COMMAND sd_path_policy_test)

# fw boot keys (#379): parse, the one-shot LP RAM flag, a bad magic ignored, and each plan against the #66 combo
add_executable(boot_keys_test
    ${CMAKE_CURRENT_SOURCE_DIR}/boot_keys_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot/boot_keys.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot/factory_plan.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/kbd_map.c
)
target_include_directories(boot_keys_test PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_boot
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board
)
target_compile_options(boot_keys_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME boot_keys_test COMMAND boot_keys_test)

# What a key sent over the console may answer (#377): dialog verdicts, the bench scope, the radio pages, label and gen
# What a key sent over the console may answer (#377): dialog verdicts, the bench scope, the radio pages, the chat and
# no-dialog sends, label and gen, holds, and the key kinds against the real kbd_map
add_executable(remote_answer_test
    ${CMAKE_CURRENT_SOURCE_DIR}/remote_answer_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/remote_answer.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/ui_keys.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/kbd_map.c
)
target_include_directories(remote_answer_test PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board
)
target_compile_options(remote_answer_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME remote_answer_test COMMAND remote_answer_test)

# The bench console scope cell MeshCore binds for the shell (#377): unbound is no scope
add_executable(bench_scope_test
    ${CMAKE_CURRENT_SOURCE_DIR}/bench_scope_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/bench_scope.c
)
target_include_directories(bench_scope_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(bench_scope_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME bench_scope_test COMMAND bench_scope_test)

# Starting MeshCore is hand-only on every key path (#400): path x origin x MeshCore's state, deferred calls included
add_executable(key_cause_test
    ${CMAKE_CURRENT_SOURCE_DIR}/key_cause_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/key_cause.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_run.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/ui_call_queue.c
)
target_include_directories(key_cause_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os)
target_compile_options(key_cause_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME key_cause_test COMMAND key_cause_test)

add_executable(mesh_journal_gen_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mesh_journal_gen_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_journal_gen.c
)
target_include_directories(mesh_journal_gen_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_journal_gen_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_journal_gen_test COMMAND mesh_journal_gen_test)

add_executable(mesh_journal_scan_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mesh_journal_scan_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_journal_scan.c
)
target_include_directories(mesh_journal_scan_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_journal_scan_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_journal_scan_test COMMAND mesh_journal_scan_test)

# Crash attribution and safe mode (#232): the LP RAM record, 2 in 3 boots, the PSRAM re-arm pair as one crash, the list
add_executable(safe_mode_policy_test
    ${CMAKE_CURRENT_SOURCE_DIR}/safe_mode_policy_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/safe_mode_policy.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/safe_mode_rec.c
)
target_include_directories(safe_mode_policy_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os)
target_compile_options(safe_mode_policy_test PRIVATE -Wall -Wextra -Werror)
target_link_libraries(safe_mode_policy_test PRIVATE Threads::Threads)
add_test(NAME safe_mode_policy_test COMMAND safe_mode_policy_test)

# Test and state-changing console forms need developer mode (#421), also under the "fw <app>" prefix
add_executable(dev_gate_test
    ${CMAKE_CURRENT_SOURCE_DIR}/dev_gate_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console/dev_gate.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console/console_sub.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console/dev_mode.c
)
target_include_directories(dev_gate_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_options(dev_gate_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME dev_gate_test COMMAND dev_gate_test)

# "fw mesh chat open|close" (#438): the parse and the channel-only decision
add_executable(mesh_chat_cmd_test
    ${CMAKE_CURRENT_SOURCE_DIR}/mesh_chat_cmd_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_chat_cmd.c
)
target_include_directories(mesh_chat_cmd_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh)
target_compile_options(mesh_chat_cmd_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME mesh_chat_cmd_test COMMAND mesh_chat_cmd_test)

# lora_decode pinned before its #212 split: per-type tables (truncations, length bytes, every version and type byte)
# with digests from the old decoder, and a differential run against it (lora_decode_ref.c, the old function verbatim)
add_executable(lora_decode_pin_test ${CMAKE_CURRENT_SOURCE_DIR}/lora_decode_pin_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/lora_decode_ref.c ${CMAKE_CURRENT_SOURCE_DIR}/../shared/lora/lora_proto.c)
target_include_directories(lora_decode_pin_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../shared/lora)
target_compile_options(lora_decode_pin_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME lora_decode_pin_test COMMAND lora_decode_pin_test)

# Tests of the files that use lichen_hex / lichen_str (#445)
target_link_libraries(reg_row_text_test PRIVATE lichen_text)
target_link_libraries(mesh_contact_fmt_test PRIVATE lichen_text)
target_link_libraries(mesh_trace_test PRIVATE lichen_text)
target_link_libraries(mesh_remote_test PRIVATE lichen_text)
target_link_libraries(mesh_rset_test PRIVATE lichen_text)
target_link_libraries(mesh_share_test PRIVATE lichen_text)
target_link_libraries(mesh_scope_test PRIVATE lichen_text)
target_link_libraries(mesh_onair_test PRIVATE lichen_text)
target_link_libraries(companion_test PRIVATE lichen_text)
target_link_libraries(crashlog_fmt_test PRIVATE lichen_text)
target_link_libraries(notify_ring_test PRIVATE lichen_text)
target_link_libraries(mesh_telem_test PRIVATE lichen_text)
target_link_libraries(mesh_rhist_test PRIVATE lichen_text)

# The update server's front door, pinned before its #447 split: every route with and without the token, wrong
# methods, malformed heads and seeded mutations; and the token's text rules
add_executable(ota_route_test ${CMAKE_CURRENT_SOURCE_DIR}/ota_route_test.c ${NPT_FW}/ota/ota_route.c ${NPT_FW}/ota/ota_proto.c)
target_include_directories(ota_route_test PRIVATE ${NPT_FW}/ota ${NPT_FW}/fw_console)
target_compile_options(ota_route_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME ota_route_test COMMAND ota_route_test)

add_executable(ota_token_test ${CMAKE_CURRENT_SOURCE_DIR}/ota_token_test.c ${NPT_FW}/ota/ota_token.c ${NPT_FW}/storage/file_replace.c
    ${NPT_FW}/ota/ota_os.c ${NPT_FW}/ota/ota_proto.c)
target_include_directories(ota_token_test PRIVATE ${NPT_FW}/ota ${NPT_FW}/fw_console ${NPT_FW}/lichen_random
    ${NPT_FW}/storage)
target_compile_definitions(ota_token_test PRIVATE OTA_TOKEN_FILE="${CMAKE_CURRENT_BINARY_DIR}/ota_token_test.txt")
target_compile_options(ota_token_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME ota_token_test COMMAND ota_token_test)

# #452: every MeshCore preset inside the radio bounds both chips share (lora_config_valid, the C6's airtime ceiling)
add_executable(radio_bounds_test ${CMAKE_CURRENT_SOURCE_DIR}/radio_bounds_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/lora/lora_proto.c ${NPT_FW}/mesh/radio_presets.c ${NPT_FW}/mesh/lora_airtime.c)
target_include_directories(radio_bounds_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../shared/lora ${NPT_FW}/mesh)
target_compile_options(radio_bounds_test PRIVATE -Wall -Wextra -Werror)
target_link_libraries(radio_bounds_test PRIVATE m)
add_test(NAME radio_bounds_test COMMAND radio_bounds_test)

# #463: the atomic file replace (storage/file_replace.c), cut after every step on a fake LittleFS and FAT
add_executable(file_replace_test ${CMAKE_CURRENT_SOURCE_DIR}/file_replace_test.c ${NPT_FW}/storage/file_replace.c)
target_include_directories(file_replace_test PRIVATE ${NPT_FW}/storage)
target_compile_options(file_replace_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME file_replace_test COMMAND file_replace_test)
# #464: the console's gate and origin pin, per developer mode, build and origin; built as a developer and a release
# image (the developer one with the off-by-default nvs-down and nvs-enc burn arms compiled in)
set(CONSOLE_PIN_SRCS ${CMAKE_CURRENT_SOURCE_DIR}/console_pin_test.c ${NPT_FW}/fw_console/dev_gate.c
    ${NPT_FW}/fw_console/dev_mode.c ${NPT_FW}/fw_console/console_sub.c ${NPT_FW}/mesh/mesh_cmd_table.c)
foreach(t console_pin_test console_pin_dev_test)
    add_executable(${t} ${CONSOLE_PIN_SRCS})
    target_include_directories(${t} PRIVATE ${NPT_FW}/fw_console ${NPT_FW}/mesh ${NPT_FW}/sdcard ${NPT_FW}/crash ${NPT_FW}/lichen_boot ${NPT_FW}/ota
        ${NPT_FW}/lichen_nvs ${NPT_FW}/lichen_os
        ${NPT_FW}/lichen_shell ${NPT_FW}/../main
        ${NPT_FW}/psram_guard ${NPT_FW}/sensors
        ${NPT_FW}/lichen_notify ${NPT_FW}/lichen_haptics ${NPT_FW}/c6link
        ${NPT_FW}/lora)
    target_compile_options(${t} PRIVATE -Wall -Wextra -Werror)
    add_test(NAME ${t} COMMAND ${t})
endforeach()
target_compile_definitions(console_pin_dev_test PRIVATE CONFIG_LICHEN_DEV_COMMANDS=1
    CONFIG_LICHEN_NVS_DEBUG_FORCE_DOWN=1 CONFIG_LICHEN_NVS_ENCRYPT_BURN_CMD=1)
# #488: the developer image with the bench-open switch (what firmware/build compiles): "dev on" also from Wi-Fi
add_executable(console_pin_bench_test ${CONSOLE_PIN_SRCS})
get_target_property(_pin_inc console_pin_dev_test INCLUDE_DIRECTORIES)
target_include_directories(console_pin_bench_test PRIVATE ${_pin_inc})
target_compile_options(console_pin_bench_test PRIVATE -Wall -Wextra -Werror)
target_compile_definitions(console_pin_bench_test PRIVATE CONFIG_LICHEN_DEV_COMMANDS=1 CONFIG_LICHEN_BENCH_OPEN=1
    CONFIG_LICHEN_NVS_DEBUG_FORCE_DOWN=1 CONFIG_LICHEN_NVS_ENCRYPT_BURN_CMD=1)
add_test(NAME console_pin_bench_test COMMAND console_pin_bench_test)

# #464: the sub-command table type: matching, the gate, the origin rules and the USB hold
add_executable(console_sub_test ${CMAKE_CURRENT_SOURCE_DIR}/console_sub_test.c ${NPT_FW}/fw_console/console_sub.c
    ${NPT_FW}/fw_console/dev_mode.c)
target_include_directories(console_sub_test PRIVATE ${NPT_FW}/fw_console)
target_compile_options(console_sub_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME console_sub_test COMMAND console_sub_test)
add_executable(console_sub_dev_test ${CMAKE_CURRENT_SOURCE_DIR}/console_sub_test.c ${NPT_FW}/fw_console/console_sub.c
    ${NPT_FW}/fw_console/dev_mode.c)
target_include_directories(console_sub_dev_test PRIVATE ${NPT_FW}/fw_console)
target_compile_options(console_sub_dev_test PRIVATE -Wall -Wextra -Werror)
target_compile_definitions(console_sub_dev_test PRIVATE CONFIG_LICHEN_DEV_COMMANDS=1)
add_test(NAME console_sub_dev_test COMMAND console_sub_dev_test)
add_executable(console_sub_bench_test ${CMAKE_CURRENT_SOURCE_DIR}/console_sub_test.c ${NPT_FW}/fw_console/console_sub.c
    ${NPT_FW}/fw_console/dev_mode.c)
target_include_directories(console_sub_bench_test PRIVATE ${NPT_FW}/fw_console)
target_compile_options(console_sub_bench_test PRIVATE -Wall -Wextra -Werror)
target_compile_definitions(console_sub_bench_test PRIVATE CONFIG_LICHEN_DEV_COMMANDS=1 CONFIG_LICHEN_BENCH_OPEN=1)
add_test(NAME console_sub_bench_test COMMAND console_sub_bench_test)

# #464: the console rule guard's fixtures: open transmitting rows, unreadable tables, and the registration tie
add_test(NAME check_console_rules_test COMMAND python3 -I ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/check_console_rules_test.py)

# #476: the use-soak plan and driver against a fake badge and clock, and the soak report split by segment
add_test(NAME soak_driver_test COMMAND python3 -I ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/soak_driver_test.py)
add_test(NAME soak_segment_test COMMAND python3 -I ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/soak_segment_test.py)

# "crash test twdt" argument parsing and claim (#479)
add_executable(crash_twdt_test ${CMAKE_CURRENT_SOURCE_DIR}/crash_twdt_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/crash/crash_twdt.c)
target_include_directories(crash_twdt_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/crash)
target_compile_definitions(crash_twdt_test PRIVATE CONFIG_LICHEN_DEV_COMMANDS=1)
target_compile_options(crash_twdt_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME crash_twdt_test COMMAND crash_twdt_test)

# The sweep of remembered passwords whose contact is gone (#413)
add_executable(mesh_pw_sweep_test ${CMAKE_CURRENT_SOURCE_DIR}/mesh_pw_sweep_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_pw_sweep.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_remote.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/lichen_str.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh/mesh_rset.c)
target_include_directories(mesh_pw_sweep_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/mesh
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/fw_console)
target_compile_options(mesh_pw_sweep_test PRIVATE -Wall -Wextra -Werror)
target_link_libraries(mesh_pw_sweep_test PRIVATE m)
add_test(NAME mesh_pw_sweep_test COMMAND mesh_pw_sweep_test)

# The registry's switches domain 0x16 (#501): rows, cfg flags, set paths into the owners' setters (recording stubs)
add_executable(reg_switch_test ${CMAKE_CURRENT_SOURCE_DIR}/reg_switch_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../shared/reg/reg.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/reg_cmd.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/reg_p4_switch.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/switch_logic.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell/idle_policy.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/settings_backup.c
    ${CMAKE_CURRENT_SOURCE_DIR}/reg_stubs_switch.c)
target_include_directories(reg_switch_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../shared/reg
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_shell ${CMAKE_CURRENT_SOURCE_DIR})
target_compile_options(reg_switch_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME reg_switch_test COMMAND reg_switch_test)

# "fw elf run" (#517): which paths the SD ELF loader's developer command accepts
add_executable(sd_elf_args_test
    ${CMAKE_CURRENT_SOURCE_DIR}/sd_elf_args_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/sd_elf_args.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/sdcard/sd_path_policy.c
)
target_include_directories(sd_elf_args_test PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/sdcard
)
target_compile_options(sd_elf_args_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME sd_elf_args_test COMMAND sd_elf_args_test)

# The SD app manifest parser and the API version check (#521)
add_executable(lichen_manifest_test
    ${CMAKE_CURRENT_SOURCE_DIR}/lichen_manifest_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/lichen_manifest.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_caps.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_ctx.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/gate_app.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/fs_path.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_ns.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_secret.c
)
target_include_directories(lichen_manifest_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(lichen_manifest_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME lichen_manifest_test COMMAND lichen_manifest_test)
# The SD apps' loader rules (#523): scan verdicts, open refusals, the load/unload state machine and its order
add_executable(sd_app_rules_test
    ${CMAKE_CURRENT_SOURCE_DIR}/sd_app_rules_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/sd_app_rules.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/lichen_manifest.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_caps.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_ctx.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/gate_app.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/fs_path.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_ns.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_secret.c
)
target_include_directories(sd_app_rules_test PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api
)
target_compile_options(sd_app_rules_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME sd_app_rules_test COMMAND sd_app_rules_test)
add_test(NAME new_app_sd_test COMMAND bash ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/new_app_sd_test.sh)
add_test(NAME check_lv_layout_test COMMAND python3 -I ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/check_lv_layout_test.py)
# The SD apps' export table (#519): sorted, unique, from the headers or the allow list, wraps never exported raw
add_executable(export_table_test ${CMAKE_CURRENT_SOURCE_DIR}/export_table_test.c)
target_compile_definitions(export_table_test PRIVATE ROOT="${CMAKE_CURRENT_SOURCE_DIR}/..")
target_compile_options(export_table_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME export_table_test COMMAND export_table_test)
add_test(NAME gen_export_table_test COMMAND python3 -I ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/gen_export_table_test.py)

# The SD apps' live blocks (#536): the map the loader sweeps at unload
add_executable(ptr_map_test ${CMAKE_CURRENT_SOURCE_DIR}/ptr_map_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/ptr_map.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/booked_sweep.c)
target_include_directories(ptr_map_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os)
target_compile_options(ptr_map_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME ptr_map_test COMMAND ptr_map_test)

# The SD apps' malloc family (#519): export_shims.c over recorded fakes of the memory book
add_executable(export_shims_test ${CMAKE_CURRENT_SOURCE_DIR}/export_shims_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/export_shims.c)
target_include_directories(export_shims_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/stubs_exports ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os
    ${CMAKE_CURRENT_SOURCE_DIR}/stubs_lvgl ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(export_shims_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME export_shims_test COMMAND export_shims_test)
# The SD apps' file calls (#533): export_file.c over a real temp directory, with recorded fakes of the SD lock and the card
add_executable(export_file_test ${CMAKE_CURRENT_SOURCE_DIR}/export_file_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/export_file.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/fs_path.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_ns.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_secret.c)
target_include_directories(export_file_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/stubs_exports
    ${CMAKE_CURRENT_SOURCE_DIR}/stubs_lvgl ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/sdcard)
target_compile_options(export_file_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME export_file_test COMMAND export_file_test)
set_tests_properties(export_file_test PROPERTIES TIMEOUT 30) # a blocking read fails the test instead of stalling the check
# The crash hook's ring of app names, internal RAM only (#520)
add_executable(panic_ring_test
    ${CMAKE_CURRENT_SOURCE_DIR}/panic_ring_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/panic_ring.c
)
target_include_directories(panic_ring_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(panic_ring_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME panic_ring_test COMMAND panic_ring_test)

# The DOOM app's key map, key ring, fps windows, WAD percent and 2x picture (#526)
add_executable(doom_logic_test
    ${CMAKE_CURRENT_SOURCE_DIR}/doom_logic_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../sdapps/doom/main/doom_logic.c
)
target_include_directories(doom_logic_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../sdapps/doom/main)
target_compile_options(doom_logic_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME doom_logic_test COMMAND doom_logic_test)

add_executable(doom_spike_test
    ${CMAKE_CURRENT_SOURCE_DIR}/doom_spike_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../sdapps/doom/main/doom_spike.c
)
target_include_directories(doom_spike_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../sdapps/doom/main)
target_compile_options(doom_spike_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME doom_spike_test COMMAND doom_spike_test)

add_executable(doom_path_test
    ${CMAKE_CURRENT_SOURCE_DIR}/doom_path_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../sdapps/doom/main/doom_path.c
)
target_include_directories(doom_path_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../sdapps/doom/main)
target_compile_options(doom_path_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME doom_path_test COMMAND doom_path_test)

add_test(NAME check_sdapp_imports_test COMMAND python3 -I ${CMAKE_CURRENT_SOURCE_DIR}/../tools/tests/check_sdapp_imports_test.py)

# Every sdapps/<id>/manifest through the real parser (#552); the glob is re-run when an app is added
file(GLOB SDAPP_MANIFESTS CONFIGURE_DEPENDS ${CMAKE_CURRENT_SOURCE_DIR}/../sdapps/*/manifest)
add_executable(sdapp_manifests_test
    ${CMAKE_CURRENT_SOURCE_DIR}/sdapp_manifests_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/lichen_manifest.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_caps.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_ctx.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/gate_app.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/fs_path.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_ns.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/app_secret.c
)
target_include_directories(sdapp_manifests_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(sdapp_manifests_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME sdapp_manifests_test COMMAND sdapp_manifests_test ${SDAPP_MANIFESTS})

add_executable(sdio_rx_idle_test ${CMAKE_CURRENT_SOURCE_DIR}/sdio_rx_idle_test.c)
target_compile_options(sdio_rx_idle_test PRIVATE -Wall -Wextra -Werror)
target_include_directories(sdio_rx_idle_test PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR}/../esp_hosted/host/mcu/eh_host_mcu_transport/include)
add_test(NAME sdio_rx_idle_test COMMAND sdio_rx_idle_test)

# The SDIO RX read cap and the bounded memory wait of the esp_hosted fork (#371)
add_executable(sdio_rx_bound_test ${CMAKE_CURRENT_SOURCE_DIR}/sdio_rx_bound_test.c)
target_compile_options(sdio_rx_bound_test PRIVATE -Wall -Wextra -Werror)
target_include_directories(sdio_rx_bound_test PRIVATE
    ${CMAKE_CURRENT_SOURCE_DIR}/../esp_hosted/host/mcu/eh_host_mcu_transport/include
    ${CMAKE_CURRENT_SOURCE_DIR}/../esp_hosted/common/eh_common/include)
add_test(NAME sdio_rx_bound_test COMMAND sdio_rx_bound_test)

# The OS video surface (#559, #527): scale steps, centred rect and bars in both frames; owner state machine and flip rule
add_executable(display_video_geom_test
    ${CMAKE_CURRENT_SOURCE_DIR}/display_video_geom_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/display_video_geom.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/display_rot.c
)
target_include_directories(display_video_geom_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board)
target_compile_options(display_video_geom_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME display_video_geom_test COMMAND display_video_geom_test)

add_executable(display_video_state_test
    ${CMAKE_CURRENT_SOURCE_DIR}/display_video_state_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/display_video_state.c
)
target_include_directories(display_video_state_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board)
target_compile_options(display_video_state_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME display_video_state_test COMMAND display_video_state_test)

# The held band strips and the acquire / pump rules of the video surface's glue (#561)
add_executable(display_video_band_test
    ${CMAKE_CURRENT_SOURCE_DIR}/display_video_band_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/display_video_band.c
)
target_include_directories(display_video_band_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board)
target_compile_options(display_video_band_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME display_video_band_test COMMAND display_video_band_test)

add_executable(display_video_rules_test
    ${CMAKE_CURRENT_SOURCE_DIR}/display_video_rules_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board/display_video_rules.c
)
target_include_directories(display_video_rules_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board)
target_compile_options(display_video_rules_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME display_video_rules_test COMMAND display_video_rules_test)

# lichen_video.h's rules (#562): the VIDEO gate, the frame cycle, stale records
add_executable(lichen_video_rules_test
    ${CMAKE_CURRENT_SOURCE_DIR}/lichen_video_rules_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/lichen_video_rules.c
)
target_include_directories(lichen_video_rules_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/board)
target_compile_options(lichen_video_rules_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME lichen_video_rules_test COMMAND lichen_video_rules_test)

add_executable(video_notice_test
    ${CMAKE_CURRENT_SOURCE_DIR}/video_notice_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api/video_notice.c
)
target_include_directories(video_notice_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(video_notice_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME video_notice_test COMMAND video_notice_test)

# Bluetooth as a Lichen OS service, the pure parts (#599, epic #73): not in the image until #73 B2 / P1 use them
add_executable(ble_policy_test
    ${CMAKE_CURRENT_SOURCE_DIR}/ble_policy_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/ble_policy.c
)
target_include_directories(ble_policy_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(ble_policy_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME ble_policy_test COMMAND ble_policy_test)

add_executable(bt_registry_test
    ${CMAKE_CURRENT_SOURCE_DIR}/bt_registry_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/bt_registry.c
)
target_include_directories(bt_registry_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(bt_registry_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME bt_registry_test COMMAND bt_registry_test)

add_executable(peer_session_test
    ${CMAKE_CURRENT_SOURCE_DIR}/peer_session_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/peer_session.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/ble_policy.c
)
target_include_directories(peer_session_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_api)
target_compile_options(peer_session_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME peer_session_test COMMAND peer_session_test)

add_executable(adv_sched_test
    ${CMAKE_CURRENT_SOURCE_DIR}/adv_sched_test.c
    ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os/adv_sched.c
)
target_include_directories(adv_sched_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/lichen_os)
target_compile_options(adv_sched_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME adv_sched_test COMMAND adv_sched_test)

# "fw pmp" PMP and PMA entry text (#608)
add_executable(pmp_fmt_test ${CMAKE_CURRENT_SOURCE_DIR}/pmp_fmt_test.c ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/crash/pmp_fmt.c)
target_include_directories(pmp_fmt_test PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../firmware/components/crash)
target_compile_options(pmp_fmt_test PRIVATE -Wall -Wextra -Werror)
add_test(NAME pmp_fmt_test COMMAND pmp_fmt_test)

# Orchestration records, lane/review writers and recover.sh against temp git repos (#667)
add_test(NAME orchestration_records_test COMMAND python3 -I ${CMAKE_CURRENT_SOURCE_DIR}/../orchestration/tools/test_records.py)

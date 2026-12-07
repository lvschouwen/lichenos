# SPDX-FileCopyrightText: 2026 Lucas van Schouwen
# SPDX-License-Identifier: Apache-2.0
# Host tests of the C reference slave's pure code (#723), under ASan and UBSan. Standalone: no ESP-IDF.
cmake_minimum_required(VERSION 3.16)
project(ref_slave_host_tests C)
enable_testing()

set(main ${CMAKE_CURRENT_SOURCE_DIR}/../main)
set(common -std=c11 -Wall -Wextra -Wpedantic -Werror -fsanitize=address,undefined -fno-sanitize-recover=all -g -O1)

add_executable(link_ref_vectors_test link_ref_vectors_test.c ${main}/link_ref.c)
target_compile_definitions(link_ref_vectors_test PRIVATE
    VECTORS_DIR="${CMAKE_CURRENT_SOURCE_DIR}/../../../shared/link/vectors")
add_executable(ref_service_test ref_service_test.c ${main}/ref_service.c ${main}/link_ref.c)

foreach(t link_ref_vectors_test ref_service_test)
    target_include_directories(${t} PRIVATE ${main})
    target_compile_options(${t} PRIVATE ${common})
    target_link_options(${t} PRIVATE -fsanitize=address,undefined)
    add_test(NAME ${t} COMMAND ${t})
endforeach()

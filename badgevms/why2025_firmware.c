/* This file is part of BadgeVMS
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU General Public License as published by
 * the Free Software Foundation, either version 3 of the License, or
 * (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * GNU General Public License for more details.
 *
 * You should have received a copy of the GNU General Public License
 * along with this program.  If not, see <http://www.gnu.org/licenses/>.
 */

#include "esp_idf_version.h"

#if ESP_IDF_VERSION < ESP_IDF_VERSION_VAL(5, 5, 0)
#error "BadgeVMS requires esp-idf 5.50 (or maybe later, who knows)"
#endif

#include "application_private.h"
#include "badgevms/device.h"
#include "badgevms/ota.h"
#include "badgevms/process.h"
#include "badgevms_config.h"
#include "compositor/compositor_private.h"
#include "device_private.h"
#include "drivers/badgevms_i2c_bus.h"
#include "drivers/bosch_bmi270.h"
#include "drivers/bosch_bme690.h"
#include "drivers/fatfs.h"
#include "drivers/socket.h"
#include "drivers/uart.h"
#include "drivers/st7703.h"
#include "drivers/tca8418.h"
#include "drivers/tty.h"
#include "drivers/wifi.h"
#include "esp_debug_helpers.h"
#include "esp_event.h"
#include "esp_log.h"
#include "esp_ota_ops.h"
#include "esp_private/panic_internal.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "init.h"
#include "logical_names.h"
#include "memory.h"
#include "nvs_flash.h"
#include "ota_private.h"
#include "task.h"
#include "drivers/esp-serial-flasher/c6_flasher.h"
#include "thirdparty/tomlc17.h"
#include "why_io.h"

#include "bootscreen.h"
#include "esp_cache.h"

#include <errno.h>
#include <string.h>
#include <unistd.h>

extern void __real_esp_panic_handler(panic_info_t *info);

static char const *TAG = "why2025_main";

void IRAM_ATTR __wrap_esp_panic_handler(panic_info_t *info) {
    if (xTaskGetApplicationTaskTag(NULL) == (void *)0x12345678) {
        task_info_t *task_info = get_task_info();
        if (task_info && task_info->pid) {
            if (task_info->file_path) {
                esp_rom_printf("Crashing in task: %u (%s)\n", task_info->pid, task_info->file_path);
            } else {
                esp_rom_printf("Crashing in task: %u\n", task_info->pid);
            }
        } else {
            esp_rom_printf("Crashing in BadgeVMS\n");
        }

        dump_mmu();
    } else {
        esp_rom_printf("Crashing in ESP-IDF task\n");
    }

    __real_esp_panic_handler(info);
}

void render_bootscreen(char const *lcd_device_name) {
    ESP_LOGI(TAG, "Loading bootscreen");

    lcd_device_t *lcd_device;
    lcd_device = (lcd_device_t *)device_get(lcd_device_name);

    static uint16_t *fb;
    lcd_device->_getfb(lcd_device, 0, (void *)&fb);

    ESP_LOGI(TAG, "Bootscreen is %d bytes", sizeof(bootscreen));

    esp_cache_msync(fb, FRAMEBUFFER_BYTES, ESP_CACHE_MSYNC_FLAG_DIR_M2C);

    uint32_t fb_cursor = 0;
    uint32_t bs_cursor = 0;
    while(fb_cursor < FRAMEBUFFER_MAX_W * FRAMEBUFFER_MAX_H) {
        uint8_t num = bootscreen[bs_cursor];
        for(uint8_t i = 0; i <= num; i++) {
            fb[fb_cursor+i] = bootscreen[bs_cursor+1] | bootscreen[bs_cursor+2] << 8;
        }
        fb_cursor += num+1;
        bs_cursor += 3;
    }

    esp_cache_msync(fb, FRAMEBUFFER_BYTES, ESP_CACHE_MSYNC_FLAG_DIR_C2M | ESP_CACHE_MSYNC_FLAG_INVALIDATE);

}

void handle_c6_config() {
    const char *filename = "FLASH0:c6_config.toml";
    FILE *fp = why_fopen(filename, "r");
    if (!fp) {
        ESP_LOGE(TAG, "Cannot open %s", filename);
        return;
    }

    toml_result_t result = toml_parse_file(fp);
    why_fclose(fp);

    if (!result.ok) {
        ESP_LOGE(TAG, "Error parsing %s: %s", filename, result.errmsg);
        return;
    }

    toml_datum_t c6_firmware_name = toml_get(result.toptab, "unique_identifier");
    if (c6_firmware_name.type != TOML_STRING) {
        toml_free(result);
        ESP_LOGE(TAG, "Error parsing unique_identifier (%d)", c6_firmware_name.type);
        return;
    }

    ESP_LOGW(TAG, "Flashing C6 (if needed) to %s", c6_firmware_name.u.s);
    flash_c6_if_needed(c6_firmware_name.u.s);

    toml_datum_t c6_firmware_drivers = toml_get(result.toptab, "drivers");
    if (c6_firmware_drivers.type != TOML_ARRAY) {
        toml_free(result);
        ESP_LOGE(TAG, "Error parsing drivers (%d)", c6_firmware_name.type);
        return;
    }

    for (int i = 0; i < c6_firmware_drivers.u.arr.size; i++) {
        if (c6_firmware_drivers.u.arr.elem[i].type != TOML_STRING) {
            ESP_LOGE(TAG, "Error parsing drivers[%d] (%d)", i, c6_firmware_drivers.u.arr.elem[i].type);
            return;
        }

        char *driver_name = malloc(sizeof(c6_firmware_drivers.u.arr.elem[i].u.s));
        strcpy(driver_name, c6_firmware_drivers.u.arr.elem[i].u.s);

        ESP_LOGW(TAG, "C6 config asked us to load driver %s", driver_name);

        device_t *(*driver_create)();

        if (strstr(driver_name, "WIFI")) {
            driver_create = wifi_create;
            ESP_LOGW(TAG, "  (wifi)");
        } else if (strstr(driver_name, "UART")) {
            driver_create = uart_create;
            ESP_LOGW(TAG, "  (uart)");
        } else {
            ESP_LOGW(TAG, "Can't map driver %s to driver_create() mapping", driver_name);
            break;
        }

        if (!device_register(driver_name, driver_create())) {
            ESP_LOGE(TAG, "Failed to initialize %s driver", driver_name);
            invalidate_ota_partition();
        }
    }
    toml_free(result);
}

int app_main(void) {
    esp_app_desc_t *desc = esp_ota_get_app_description();
    printf("BadgeVMS version '%s' Initializing...\n", desc->version);

    size_t free_ram = heap_caps_get_free_size(MALLOC_CAP_DEFAULT);
    ESP_LOGW(TAG, "Free main memory: %zi", free_ram);

    // If this fails we won't make it past here
    memory_init();

    if (!task_init()) {
        ESP_LOGE(TAG, "Failed to initialize tasking subsystem");
        invalidate_ota_partition();
    }

    if (!device_init()) {
        ESP_LOGE(TAG, "Failed to initialize device subsystem");
        invalidate_ota_partition();
    }

    if (!logical_names_system_init()) {
        ESP_LOGE(TAG, "Failed to initialize logical names subsystem");
        invalidate_ota_partition();
    }

    ESP_ERROR_CHECK(esp_event_loop_create_default());

    if (!device_register("PANEL0", st7703_create())) {
        ESP_LOGE(TAG, "Failed to initialize PANEL0 driver");
        invalidate_ota_partition();
    }

    render_bootscreen("PANEL0");

    esp_err_t ret = nvs_flash_init();
    if (ret == ESP_ERR_NVS_NO_FREE_PAGES || ret == ESP_ERR_NVS_NEW_VERSION_FOUND) {
        ESP_ERROR_CHECK(nvs_flash_erase());
        ret = nvs_flash_init();
    }

    if (!device_register("FLASH0", fatfs_create_spi("FLASH0", "storage", true))) {
        ESP_LOGE(TAG, "Failed to initialize FLASH0 driver");
        invalidate_ota_partition();
    }

    // Allowed to fail
    device_register("SD0", fatfs_create_sd("SD0", true));

    if (device_get("SD0")) {
        logical_name_set("STORAGE:", "SD0:, FLASH0:", false);
        logical_name_set("APPS:", "SD0:[BADGEVMS.APPS], FLASH0:[BADGEVMS.APPS]", false);
        application_init("APPS:", "SD0:[BADGEVMS.APPS]", "FLASH0:[BADGEVMS.APPS]");
    } else {
        logical_name_set("STORAGE:", "FLASH0:", false);
        logical_name_set("APPS:", "FLASH0:[BADGEVMS.APPS]", false);
        application_init("APPS:", NULL, "FLASH0:[BADGEVMS.APPS]");
    }

    handle_c6_config();

    if (!device_register("SOCKET0", socket_create())) {
        ESP_LOGE(TAG, "Failed to initialize SOCKET0 driver");
        invalidate_ota_partition();
    }

    if (!device_register("KEYBOARD0", tca8418_keyboard_create())) {
        ESP_LOGE(TAG, "Failed to initialize KEYBOARD0 driver");
        invalidate_ota_partition();
    }

    if (!device_register("TT01", tty_create(true, true))) {
        ESP_LOGE(TAG, "Failed to initialize TT01 driver");
        invalidate_ota_partition();
    }

    if (!device_register("I2CBUS0", badgevms_i2c_bus_create("I2CBUS0", 0, I2C0_MASTER_FREQ_HZ))) {
        ESP_LOGE(TAG, "Failed to initialize I2CBUS0 driver");
        invalidate_ota_partition();
    }

    if (!device_register("ORIENTATION0", bosch_bmi270_sensor_create())) {
        ESP_LOGE(TAG, "Failed to initialize ORIENTATION0 driver");
        // invalidate_ota_partition();
    }

    if (!device_register("GAS0", bosch_bme690_sensor_create())) {
        ESP_LOGE(TAG, "Failed to initialize GAS0 driver");
        // invalidate_ota_partition();
    }

    if (!compositor_init("PANEL0", "KEYBOARD0")) {
        ESP_LOGE(TAG, "Failed to initialize compositor");
        invalidate_ota_partition();
    }

    logical_name_set("SEARCH", "FLASH0:[SUBDIR], FLASH0:[SUBDIR.ANOTHER]", false);

    printf("BadgeVMS is ready\n");
    free_ram = heap_caps_get_free_size(MALLOC_CAP_DEFAULT);
    ESP_LOGW(
        TAG,
        "Free main memory: %zi, free PSRAM pages: %zi/%zi, running processes %u",
        free_ram,
        get_free_psram_pages(),
        get_total_psram_pages(),
        get_num_tasks()
    );

    run_init();

    ESP_LOGE(TAG, "Killed init, rebooting");
    esp_restart();
    return 0;
}

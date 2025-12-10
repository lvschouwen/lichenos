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


#include "uart.h"

#include "driver/gpio.h"
#include "driver/uart.h"
#include "esp-serial-flasher/slave_c6_flasher.h"

#include "esp_log.h"
#include "task.h"

#include <unistd.h>

#define TAG "uart"

static const uart_port_t uart_num = UART_NUM_2;

static const uart_config_t uart_config = {
    .baud_rate = 115200,
    .data_bits = UART_DATA_8_BITS,
    .parity = UART_PARITY_DISABLE,
    .stop_bits = UART_STOP_BITS_1,
    .flow_ctrl = UART_HW_FLOWCTRL_CTS_RTS,
    .rx_flow_ctrl_thresh = 122,
};

static int uart_write(void const *buf, size_t len) {
    int length = -1;
    length = uart_write_bytes(uart_num, (const char*)buf, len);
    ESP_ERROR_CHECK(uart_wait_tx_done(uart_num, 100));
    return length;
}

static int uart_read(void *buf) {
    int length = -1;
    ESP_ERROR_CHECK(uart_get_buffered_data_len(uart_num, (size_t*)&length));
    length = uart_read_bytes(uart_num, buf, length, 100);
    return length;
}

device_t *uart_create() {
    ESP_LOGW(TAG, "Flashing C6 (if needed)");
    flash_slave_c6_if_needed();

    uart_device_t *dev = (uart_device_t *)malloc(sizeof(uart_device_t));
    if (!dev) {
        ESP_LOGE(TAG, "Failed to allocate memory for uart device");
        return NULL;
    }

    const int uart_buffer_size = (1024 * 2);
    QueueHandle_t uart_queue;
    ESP_ERROR_CHECK(uart_driver_install(uart_num, uart_buffer_size, uart_buffer_size, 10, &uart_queue, 0));

    ESP_LOGW(TAG, "Configuring");
    ESP_ERROR_CHECK(uart_param_config(uart_num, &uart_config));
    ESP_ERROR_CHECK(uart_set_pin(uart_num, GPIO_NUM_16, GPIO_NUM_15, UART_PIN_NO_CHANGE, UART_PIN_NO_CHANGE));

    device_t *base_dev = (device_t *)dev;

    base_dev->type   = DEVICE_TYPE_UART;
    dev->_write = uart_write;
    dev->_read  = uart_read;

    ESP_LOGW(TAG, "Done");

    return (device_t *)dev;
}
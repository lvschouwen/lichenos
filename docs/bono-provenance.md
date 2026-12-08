# BONO panel init, provenance

`platform/esp32p4/src/dsi/bono.rs` holds the 24-entry init table of the BONO 720x720 MIPI-DSI panel
(Sitronix ST7703). Each value is a controller register setting that the glass requires.

| Source | Entries | Licence |
|---|---|---|
| espressif/esp_lcd_st7703 1.0.4 default table | B9 B1 B3 B4 B5 BA BC BF C0 C6 C8 CC E3 EF, delays 250/50 ms | Apache-2.0 |
| BONO glass settings first published in BadgeVMS (HP van Braam, 2025) | B2 B6 B8 C1 C7 E0 E9 EA | published under GPL-3.0; carried as register data |

Why the second group is treated as hardware data (owner decision #776): B2 bytes 1-2 follow from the panel
size by the datasheet formula; B6 is one VCOM level and E0 a gamma curve, both measured per glass; E9/EA are the
gate-in-panel signal map of the panel. Seven public Linux ST7703 tables use different values for the same
registers, so each value is glass-specific; a wrong value breaks the display. The register order is ascending
command id, only B9 first and sleep-out/display-on last are required (datasheet).
Not found: the BONO vendor's own init file or datasheet.
Values must not be changed without a bench check.

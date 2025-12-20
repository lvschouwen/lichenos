#!/bin/env python

import sys, PIL.Image

img = PIL.Image.open(sys.stdin.buffer)
imr = img.transpose(PIL.Image.Transpose.ROTATE_90).convert()
d = img.transpose(PIL.Image.Transpose.ROTATE_90).getdata()

cursor = 0
chunk = 0

print("unsigned char const bootscreen[] = {")

while cursor < len(d):
  identical_pixels = 0  
  color = d[cursor]
  while cursor < len(d) and color == d[cursor] and identical_pixels < 255:
    identical_pixels += 1
    cursor += 1
    
  c565 = ((color[2] & 0xF8) << 8) | ((color[1] & 0xFC) << 3) | (color[0] >> 3)
  print(f" 0x{identical_pixels-1:02x}, 0x{c565 & 0xff:02x}, 0x{c565 >> 8:02x},", end='')
  chunk += 1
  if chunk > 4:
    print()
    chunk = 0
  identical_pixels = 0
print("};")

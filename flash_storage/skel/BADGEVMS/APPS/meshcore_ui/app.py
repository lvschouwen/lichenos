import sys, time, badge_compositor, badge_uart, framebuf

# borrowed from https://github.com/mattytrentini/micropython-hexdump
def hd(buf):
  m = memoryview(buf)
  for i in range(0, len(m), 16):
    line = m[i:i+16]
    print("{:08x}  ".format(i),
      line[:8].hex(" "), "  ",
      line[8:].hex(" ") if len(line) > 8 else "  ",
      " " * 3 * (16-len(line)-1),
      "  |",
      "".join(chr(x) if 31 < x < 127 else "." for x in line),
      "|", sep="")
  print("{:08x}  ".format(len(m)))

def p(text):
  print(f"\033[96m\033[1m[MeshCore UI]\033[0m \033[94m{text}\033[0m")

p(f"Python {sys.version}")
p(f"argv: {sys.argv}")

win = badge_compositor.window("MeshCore UI", 720, 720, 1)
win.framebuffer_create()
fb = framebuf.FrameBuffer(win.pixels(), 720, 720, framebuf.RGB565)

uart = badge_uart.UART()

while True:
  data = uart.read()
  if len(data) >0:
    p(f"got {len(data)} bytes:")
    hd(data)

  e = win.event_poll()
  if e is not None:
    p(f"Event: {e}")
    if e.type == 3 and e.scancode == 41:
      p("ESC pressed, exiting")
      sys.exit(0)

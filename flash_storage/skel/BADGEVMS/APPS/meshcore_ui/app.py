import sys, os, time, badge_compositor, badge_uart, framebuf

helpers = __import__("APPS:[meshcore_ui]helpers")

# borrowed from https://stackoverflow.com/a/41991139
all_names = [name for name in dir(helpers) if not name.startswith('_')]
globals().update({name: getattr(helpers, name) for name in all_names})

p(f"Python {sys.version}; {sys.implementation._machine}")
p(f"argv: {sys.argv}")

win = badge_compositor.window("MeshCore UI", 9000, 9000, 1)
win.framebuffer_create()

win_size = win.size_get()

fb = framebuf.FrameBuffer(win.pixels(), 720, 720, framebuf.RGB565)

uart = badge_uart.UART()

def draw_buttons():
  button_width = win_size[0]/7.5
  button_positions = [0.25, 1.25, 2.25, 4.25, 5.25, 6.25]
  button_colors = [0xf800, 0xfbe0, 0xffe0, 0x07e0, 0x001f, 0x881f]
  for i in range(6):
    fb.rect(
      int(button_positions[i]*button_width) + 2,
      win_size[1] - 48,
      int(button_width) - 4,
      32,
      button_colors[i],
      True
    )

draw_buttons()

while True:
  data = uart.read()
  if len(data) >0:
    p(f"got {len(data)} bytes:")
    hd(data)

  e = win.event_poll()
  if e is not None:
    p(f"Event: {e}")
    if e.type == Event.KEY_UP and e.scancode == Key.ESC:
      p("ESC pressed, exiting")
      sys.exit(0)
    if e.type == Event.KEY_DOWN:
      if e.scancode == Key.SQUARE:
        uart.write(b"<\x02\x00\x07\x01")

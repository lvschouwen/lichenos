import sys, time, badge_compositor

def p(text):
  print(f"\033[96m\033[1m[MeshCore UI]\033[0m \033[94m{text}\033[0m")

p(f"Python {sys.version}")
p(f"argv: {sys.argv}")

# ~ win = badge_compositor.window("MeshCore UI", 720, 720, 0)
win = badge_compositor.window("MeshCore UI", 500, 400, 0)
fb = win.framebuffer_create()


while True:
  e = win.event_poll(True)
  p(f"Event: {e}")
  if e.type == 3 and e.scancode == 41:
    p("ESC pressed, exiting")
    sys.exit(0)

# ~ while True:
  # ~ e = win.event_poll()
  # ~ if e is not None:
    # ~ p(f"Event: {e}")

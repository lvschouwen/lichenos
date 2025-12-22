import builtins, sys, os, time, badge_compositor, badge_uart, framebuf

__import__("APPS:[meshcore_ui]helpers")

imp("constants")
imp("ctx")
imp("contact")
imp("channel")
imp("key")
imp("cmd")

def sync():
  CMD.send(CMD_APP_START, b"\3      why2025-badge")
  CMD.send(CMD_DEVICE_QUERY, b"\3")
  CMD.send(CMD_GET_CONTACTS, b"")
  
  for i in range(ctx.max_channels):
    CMD.send(CMD_GET_CHANNEL, bytes([i]))

  p(f"contacts: {len(ctx.contacts)}/{ctx.max_contacts}")
  p(f"channels: {len(ctx.channels)}/{ctx.max_channels}")


def main():
  p(f"Python {sys.version}; {sys.implementation._machine}")
  p(f"argv: {sys.argv}")

  builtins.win = badge_compositor.window("MeshCore UI", 9000, 9000, WINDOW_FLAG_FULLSCREEN | WINDOW_FLAG_DOUBLE_BUFFERED)
  # ~ builtins.win = badge_compositor.window("MeshCore UI", 600, 480, WINDOW_FLAG_DOUBLE_BUFFERED)
  (win_width, win_height) = win.size_get()
  win.framebuffer_create()
  builtins.fb = framebuf.FrameBuffer(win.pixels(), win_width, win_height, framebuf.RGB565)
  imp("ui")

  builtins.uart = badge_uart.UART()
  p(f"Reading and flushing initial UART buffer ({len(uart.read())} bytes)")

  sync()
  UI.draw()

  while True:
    CMD.recv()

    ev = win.event_poll()
    if ev is not None:
      if ev.type == Event.KEY_UP and ev.scancode == Key.ESC:
        p("ESC pressed, exiting")
        sys.exit(0)
      if ev.type == Event.KEY_DOWN:
        if Key.SQUARE <= ev.scancode <= Key.DIAMOND:
          ctx.screen = ev.scancode - Key.SQUARE
          UI.draw()
        elif ev.mod == Mod.CTRL:
          if ev.scancode == Key.DOWN:
            ctx.scroll_pos[ctx.screen] += 1
            if ctx.scroll_pos[ctx.screen] > ctx.scroll_max[ctx.screen]:
              ctx.scroll_pos[ctx.screen] = 0
            UI.draw()
          elif ev.scancode == Key.UP:
            ctx.scroll_pos[ctx.screen] -= 1
            if ctx.scroll_pos[ctx.screen] < 0:
              ctx.scroll_pos[ctx.screen] = ctx.scroll_max[ctx.screen]
            UI.draw()


if __name__ == "__main__":
  main()
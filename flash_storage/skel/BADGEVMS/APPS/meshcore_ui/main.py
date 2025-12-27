import builtins, sys, os, time, badge_compositor, badge_uart, framebuf, json

# BadgeVMS uses weird paths without "/", and the micropython import
# mechanism can't deal with it, so we import via __import__()
# and we abuse builtins everywhere across the entire project

__import__("APPS:[meshcore_ui]helpers")

imp("constants")
imp("ctx")
imp("contact")
imp("channel")
imp("message")
imp("key")
imp("cmd")

# badge micropython time is broken
# TODO: in time, fix time, if you have the time
#builtins.datetime = imp("datetime")

def sync():
  CMD.send(CMD_APP_START, b"\3      why2025-badge")
  CMD.send(CMD_DEVICE_QUERY, b"\3")
  CMD.send(CMD_GET_CONTACTS, b"")

  for i in range(ctx.max_channels):
    CMD.send(CMD_GET_CHANNEL, bytes([i]))

  p(f"people:   {len(ctx.people  )}/{ctx.max_contacts}")
  p(f"contacts: {len(ctx.contacts)}/{ctx.max_contacts}")
  p(f"channels: {len(ctx.channels)}/{ctx.max_channels}")

  CMD.send(CMD_SYNC_NEXT_MESSAGE, b"")

def main():
  p(f"Python {sys.version}; {sys.implementation._machine}")
  p(f"argv: {sys.argv}")

  builtins.win = badge_compositor.window("MeshCore UI", 9000, 9000, WINDOW_FLAG_FULLSCREEN | WINDOW_FLAG_DOUBLE_BUFFERED)
  (win_width, win_height) = win.size_get()
  win.framebuffer_create()
  builtins.fb = framebuf.FrameBuffer(win.pixels(), win_width, win_height, framebuf.RGB565)
  imp("ui")
  
  p("trying UART")
  try:
    builtins.uart = badge_uart.UART()
  except Exception as ex:
    p("drawing error dialog")
    UI.error_no_uart()
    while True:
      ev = win.event_poll()
      if ev is not None and ev.type == Event.KEY_UP and ev.scancode == Key.ESC:
        p("ESC pressed, exiting")
        sys.exit(0)

  p(f"Reading and flushing initial UART buffer ({len(uart.read())} bytes)")

  # TODO: show some sort of loading screen during initial sync
  sync()
  UI.draw()

  while True:
    CMD.recv()

    ev = win.event_poll()
    if ev is not None:
      p(f"Event: {ev}")
      if ev.type == Event.KEY_UP and ev.scancode == Key.ESC:
        p("ESC pressed, exiting")
        sys.exit(0)
      if ev.type == Event.KEY_DOWN:
        if ev.mod == Mod.CTRL:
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
          elif ev.text == "q":
            p("Testing json:")
            p(ctx.channels[2])
            p(json.dumps(ctx.channels[2]))
        elif Key.SQUARE <= ev.scancode <= Key.DIAMOND:
          ctx.screen = ev.scancode - Key.SQUARE
          ctx.input_buffer = ""
          ctx.input_buffer_pos = 0
          UI.draw()
        elif 32 <= ord(ev.text) <= 126:
          buf = ctx.input_buffer
          pos = ctx.input_buffer_pos
          ctx.input_buffer = f"{buf[:pos]}{ev.text}{buf[pos:]}"
          ctx.input_buffer_pos += 1
          UI.draw()
        elif ev.scancode == Key.RIGHT:
          ctx.input_buffer_pos += 1
          if ctx.input_buffer_pos > len(ctx.input_buffer):
            ctx.input_buffer_pos = len(ctx.input_buffer)
          UI.draw()
        elif ev.scancode == Key.LEFT:
          ctx.input_buffer_pos -= 1
          if ctx.input_buffer_pos < 0:
            ctx.input_buffer_pos = 0
          UI.draw()
        elif ev.scancode == Key.BACKSPACE:
          if ctx.input_buffer_pos > 0:
            buf = ctx.input_buffer
            pos = ctx.input_buffer_pos
            ctx.input_buffer = f"{buf[:pos-1]}{ev.text}{buf[pos:]}"
            ctx.input_buffer_pos -= 1
            UI.draw()
        elif ev.scancode == Key.RETURN:
          if len(ctx.input_buffer) > 0 and type(ctx.selected[ctx.screen]) in [Contact, Channel]:
            p(f"sending {ctx.input_buffer}")
            ctx.selected[ctx.screen].send(ctx.input_buffer)
            ctx.input_buffer = ""
            ctx.input_buffer_pos = 0
            UI.draw()

if __name__ == "__main__":
  main()
import builtins, framebuf

class UI:
  ezFBfont = imp("ezFBfont").ezFBfont
  spleen = imp("ezFBfont_spleen_16x32_full_32")
  helv = imp("ezFBfont_helvR18_full_29")

  colors = [0xf800, 0xfbe0, 0xffe0, 0x07e0, 0x001f, 0x881f]
  titles = ["People", "Channels", "Contacts", "Foo", "Bar", "Settings"]

  (win_width, win_height) = win.size_get()

  panel_width = 0
  panel_height = 0

  # TODO: proper colorscheme/theme support
  black = 0x0000
  white = 0xffff

  # for visual debugging purposes
  # ~ black = 0x528a
  # ~ white = 0xb596

  def draw(self):
    fb.fill(self.black)

    self.draw_buttons()
    self.draw_panel()
    self.draw_main()

    # panel outline
    fb.rect(16, 16, self.panel_width + 8, self.panel_height + 8, 0xffff)

    # main area outline
    x = 20 + self.panel_width + 8
    fb.rect(x, 16, self.win_width - 16 - x, self.panel_height + 8, 0xffff)

    # accent color line
    for y in range(57, 60):
      fb.hline(0, y, self.win_width, self.colors[ctx.screen])

    win.window_present(False)


  def draw_buttons(self):
    button_width = self.win_width // 7.5
    button_positions = [0.25, 1.25, 2.25, 4.25, 5.25, 6.25]
    for i in range(6):
      fb.rect(
        int(button_positions[i]*button_width) + 2,
        self.win_height - 80,
        int(button_width) - 4,
        64,
        self.colors[i],
        True
      )

  def draw_panel(self):
    self.panel_height = self.win_height - 112
    self.panel_width = int(self.win_width * 2.25 // 7.5 - 26)

    items = []
    if ctx.screen == SCREEN_PEOPLE:
      items = ctx.people
    elif ctx.screen == SCREEN_CHANNELS:
      items = ctx.channels
    elif ctx.screen == SCREEN_CONTACTS:
      self.panel_width = int(self.win_width * 3.25 // 7.5 - 26)
      items = ctx.contacts
    else:
      return

    ctx.scroll_max[ctx.screen] = len(items) - 1

    scroll_height = self.panel_height - 36
    line_height = self.helv.height() + 4

    writer = self.ezFBfont(fb, self.spleen)
    writer.write(self.titles[ctx.screen], 20, 20, fg=self.colors[ctx.screen], bg=self.black)

    scroll_fb = framebuf.FrameBuffer(bytearray(self.panel_width * scroll_height * 2), self.panel_width, scroll_height, framebuf.RGB565)
    writer = self.ezFBfont(scroll_fb, self.helv)

    offset = 0
    if (scroll_height//line_height) > ctx.scroll_max[ctx.screen]:
      # this makes the scroll position "stick" at 2/3rds when not close to first or last item
      offset_mid = (scroll_height * 2//3) // line_height
      offset_max = (scroll_height * 1//3) // line_height - 1
      offset = min(max(0,  ctx.scroll_pos[ctx.screen] - offset_mid ),  offset_max)

    for i, item in enumerate(items):
      y = 6 + (line_height * (i-offset))
      if i == ctx.scroll_pos[ctx.screen]:
        writer.write(item.name, 0, y, fg=self.black, bg=self.colors[ctx.screen])
        ctx.selected[ctx.screen] = item
      else:
        writer.write(item.name, 0, y, fg=self.white, bg=self.black)

    fb.blit(scroll_fb, 20, 60)

  def draw_main(self):
    x = 20 + self.panel_width + 12

    writer = self.ezFBfont(fb, self.spleen)
    writer.write(ctx.selected[ctx.screen].name, x, 20, fg=self.white, bg=self.black)

builtins.UI = UI()
  
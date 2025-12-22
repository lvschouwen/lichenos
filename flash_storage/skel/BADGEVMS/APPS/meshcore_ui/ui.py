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

  def draw(self):
    fb.fill(0x0000)

    self.draw_buttons()
    self.draw_panel()
    self.draw_main()

    fb.rect(16, 16, self.panel_width + 8, self.panel_height + 8, 0xffff)

    x = 20 + self.panel_width + 8
    fb.rect(x, 16, self.win_width - 16 - x, self.panel_height + 8, 0xffff)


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
    self.panel_width = (self.win_width - 40) // 4

    items = []
    if ctx.screen == SCREEN_PEOPLE:
      items = ctx.people
    elif ctx.screen == SCREEN_CHANNELS:
      items = ctx.channels
    elif ctx.screen == SCREEN_CONTACTS:
      self.panel_width = (self.win_width - 40) * 3 // 7.5
      items = ctx.contacts
    else:
      return

    ctx.scroll_max[ctx.screen] = len(items)-1

    scroll_height = self.panel_height - 60

    writer = self.ezFBfont(fb, self.spleen)
    writer.write(self.titles[ctx.screen], 20, 20, fg=self.colors[ctx.screen], bg=0x0000)


    p(f"scroll_fb = framebuf.FrameBuffer(bytearray({self.panel_width} * {scroll_height} * 2), {self.panel_width}, {scroll_height}, framebuf.RGB565)")
    p(f"scroll_fb = framebuf.FrameBuffer(bytearray({self.panel_width * scroll_height * 2}), {self.panel_width}, {scroll_height}, {framebuf.RGB565})")
    scroll_fb = framebuf.FrameBuffer(bytearray(self.panel_width * scroll_height * 2), self.panel_width, scroll_height, framebuf.RGB565)
    writer = self.ezFBfont(scroll_fb, self.helv)
    line_height = self.helv.height() + 6

    # this makes the scroll position "stick" at 2/3rds when not close to first or last item
    offset     = min(max(0,  ctx.scroll_pos[ctx.screen] - ((scroll_height * 2//3) // line_height) ),  (scroll_height//line_height) - 3)
    p(f"offset = min(max(0, {ctx.scroll_pos[ctx.screen] - ((scroll_height * 2//3) // line_height)}), {(scroll_height//line_height) - 3})")

    for i, item in enumerate(items):
      y = (line_height * (i-offset))
      if i == ctx.scroll_pos[ctx.screen]:
        writer.write(item.name, 0, 0+y, fg=0x0000, bg=self.colors[ctx.screen])
        ctx.selected[ctx.screen] = item
      else:
        writer.write(item.name, 0, 0+y, fg=0xffff, bg=0x0000)

    fb.blit(scroll_fb, 20, 68)

  def draw_main(self):
    x = 20 + self.panel_width + 12

    writer = self.ezFBfont(fb, self.spleen)
    writer.write(ctx.selected[ctx.screen].name, x, 20, fg=0xffff, bg=0x0000)

builtins.UI = UI()
  
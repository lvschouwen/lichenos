import builtins, framebuf, gc, time

class UI:
  def __init__(self):
    self.colors = [0xf800, 0xfbe0, 0xffe0, 0x07e0, 0x001f, 0x881f]
    self.titles = ["People", "Channels", "Contacts", "Foo", "Bar", "Settings"]

    (self.win_width, self.win_height) = win.size_get()

    self.panel_width = 0
    self.panel_height = 0

    self.main_width = 0
    self.main_height = 0

    self.input_width = 0
    self.input_height = 0

    # TODO: proper colorscheme/theme support
    self.black        = 0x0000
    self.white        = 0xffff
    self.timestamp_fg = 0x9492
    self.selfmsg_fg   = 0x7dff
    self.error_fg     = 0xffe0
    self.error_bg     = 0xf800
    self.loading_fg   = 0xffe0
    self.loading_bg   = 0x0400

    self.ezFBfont  = imp("ezFBfont").ezFBfont
    self.spleen    = imp("ezFBfont_spleen_16x32_full_32")

    # show loading screen after loading first font
    # before loading other fonts
    self.loading_screen()

    self.pt_sans_M = imp("ezFBfont_PTSans_18_latin_28")
    self.pt_sans_S = imp("ezFBfont_PTSans_12_latin_19")


  def draw(self):
    draw_start = time.time_ns()
    fb.fill(self.black)

    self.panel_height = self.win_height - 112
    self.panel_width = int(self.win_width * 2.25 // 7.5 - 26)

    self.draw_buttons()
    self.draw_panel()

    self.input_width = self.win_width - 52 - self.panel_width
    self.input_height = 42

    self.main_width = self.input_width
    self.main_height = self.panel_height - self.input_height + 8

    self.draw_main()
    self.draw_input()

    # panel outline
    fb.rect(16, 16, self.panel_width + 8, self.panel_height + 8, 0xffff)

    # main area outline
    x = 20 + self.panel_width + 8
    fb.rect(x, 16, self.main_width + 8, self.main_height, 0xffff)

    # input outline
    fb.rect(x, 16 + self.main_height - 1, self.input_width + 8, self.input_height, 0xffff)

    # accent color line
    for y in range(57, 60):
      fb.hline(0, y, self.win_width, self.colors[ctx.screen])

    # unfinished software warning
    writer = self.ezFBfont(fb, self.pt_sans_M, fg=0xffe0, bg=0xf800, halign="right")
    line_height = self.pt_sans_M.height()

    fb.rect(self.win_width - 200, 0, 200, 4 + line_height * 3, 0xf800, True)
    writer.write("Very unfinished",  self.win_width-4, 4+line_height*0)
    writer.write("software, see",    self.win_width-4, 4+line_height*1)
    writer.write("peetz0r.nl/badge", self.win_width-4, 4+line_height*2)

    win.window_present(False)
    draw_end = time.time_ns()
    p(f"Drew UI in {(draw_end - draw_start)//1e6} ms")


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
    line_height = self.pt_sans_M.height() + 4

    writer = self.ezFBfont(fb, self.spleen)
    writer.write(self.titles[ctx.screen], 20 + self.panel_width//2, 20, fg=self.colors[ctx.screen], bg=self.black, halign="center")

    gc.collect() # explicitly make space for the FrameBuffer, otherwise it sometimes fails
    scroll_fb = framebuf.FrameBuffer(bytearray(self.panel_width * scroll_height * 2), self.panel_width, scroll_height, framebuf.RGB565)
    writer = self.ezFBfont(scroll_fb, self.pt_sans_M)

    offset = 0
    if (scroll_height//line_height) > ctx.scroll_max[ctx.screen]:
      # this makes the scroll position "stick" at 2/3rds when not close to first or last item
      offset_mid = (scroll_height * 2//3) // line_height
      offset_max = (scroll_height * 1//3) // line_height - 1
      offset = min(max(0,  ctx.scroll_pos[ctx.screen] - offset_mid ),  offset_max)

    for i, item in enumerate(items):
      y = 6 + (line_height * (i-offset))
      if i == ctx.scroll_pos[ctx.screen]:
        scroll_fb.rect(0, y-2, self.panel_width, line_height+3, self.colors[ctx.screen], True)
        writer.write(item.name, 0, y, fg=self.black, bg=self.colors[ctx.screen])
        ctx.selected[ctx.screen] = item
      else:
        writer.write(item.name, 0, y, fg=self.white, bg=self.black)

    fb.blit(scroll_fb, 20, 60)

  def draw_main(self):
    x = 20 + self.panel_width + 12

    if ctx.screen == SCREEN_FOO:
      title = "Foo"
    elif ctx.screen == SCREEN_BAR:
      title = "Bar"
    elif ctx.screen == SCREEN_SETTINGS:
      title = "Settings"
    else:
      title = ctx.selected[ctx.screen].name
    
    writer = self.ezFBfont(fb, self.spleen)
    writer.write(title, x + self.main_width // 2, 20, fg=self.white, bg=self.black, halign="center")

    scroll_height = self.main_height - 36
    line_height = self.pt_sans_M.height() + 4

    gc.collect() # explicitly make space for the FrameBuffer, otherwise it sometimes fails
    scroll_fb = framebuf.FrameBuffer(bytearray(self.main_width * scroll_height * 2), self.main_width, scroll_height, framebuf.RGB565)
    writer = self.ezFBfont(scroll_fb, self.pt_sans_M)
    timewriter = self.ezFBfont(scroll_fb, self.pt_sans_S)

    if ctx.screen in [SCREEN_PEOPLE, SCREEN_CHANNELS]:
      max_lines = scroll_height // line_height + 1
      msgs = ctx.selected[ctx.screen].messages[-max_lines:]

      for i, message in enumerate(msgs):
        y = scroll_height - (len(msgs) - i) * line_height - 4

        if type(message) == SelfMessage:
          writer.write(message.text, self.main_width - 8, y, fg=self.selfmsg_fg, bg=self.black, halign="right")
          continue

        time = f"{message.sender_timestamp % (24*3600) // 3600 +1:02}:{message.sender_timestamp % (60*60) // 60:02}"
        timewriter.write(time,      2, y + 4, fg=self.timestamp_fg, bg=self.black)
        writer.write(message.text, 48, y,     fg=self.white, bg=self.black)

    fb.blit(scroll_fb, x, 60)

  def draw_input(self):
    gc.collect() # explicitly make space for the FrameBuffer, otherwise it sometimes fails
    input_fb = framebuf.FrameBuffer(bytearray(self.input_width * self.input_height * 2), self.input_width, self.input_height, framebuf.RGB565)
    writer = self.ezFBfont(input_fb, self.pt_sans_M)
    
    buf = ctx.input_buffer
    pos = ctx.input_buffer_pos    
    writer.write(f"> {buf}"       , 8, 8, fg=self.white, bg=self.black)
    writer.write(f"> {buf[:pos]}_", 8, 8, fg=self.white, bg=self.black)

    fb.blit(input_fb, 20 + self.panel_width + 10, 16 + self.main_height - 2)


  def error_no_uart(self):
    fb.fill(self.black)

    writer = self.ezFBfont(fb, self.pt_sans_M, fg=self.error_fg, bg=self.error_bg, halign="center", valign="center")
    line_height = self.pt_sans_M.height()

    width = 400
    height = line_height * 10

    fb.rect((self.win_width - width)//2, (self.win_height - height)//2, width, height, self.error_bg, True)
    writer.write("FATAL ERROR!",                     self.win_width//2, self.win_height//2 + line_height * -4)
    writer.write("Could not load device 'UART0'.",   self.win_width//2, self.win_height//2 + line_height * -2)
    writer.write("You should reflash the ESP32-C6",  self.win_width//2, self.win_height//2 + line_height *  0)
    writer.write("to 'MeshCore (Internal UI)'",      self.win_width//2, self.win_height//2 + line_height *  1)
    writer.write("in the BadgeVMS settings app.",    self.win_width//2, self.win_height//2 + line_height *  2)
    writer.write("Press ESC to exit",                self.win_width//2, self.win_height//2 + line_height *  4)

    win.window_present(False)

  def loading_screen(self):
    fb.fill(self.black)

    writer = self.ezFBfont(fb, self.spleen, fg=self.loading_fg, bg=self.loading_bg, halign="center", valign="center")

    width = 360
    height = 180

    fb.rect((self.win_width - width)//2, (self.win_height - height)//2, width, height, self.loading_bg, True)
    writer.write("Loading...", self.win_width//2, self.win_height//2)

    win.window_present(False)

builtins.UI = UI()

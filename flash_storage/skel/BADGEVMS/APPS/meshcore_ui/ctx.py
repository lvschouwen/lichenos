import builtins

class ctx:
  people   = []
  contacts = []
  channels = []

  max_contacts = 0
  max_channels = 0

  scroll_pos = [0]*6
  scroll_max = [0]*6

  selected = [None]*6

  screen = SCREEN_CHANNELS

  input_buffer = ""
  input_buffer_pos = 0

builtins.ctx = ctx()
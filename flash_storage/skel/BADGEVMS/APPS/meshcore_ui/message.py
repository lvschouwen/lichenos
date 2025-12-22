import builtins

class Message:

  snr               = 0
  path_len          = 0
  txt_type          = 0
  sender_timestamp  = 0
  text              = ""

  def __init__(self, fields = None, text = None):
    if fields:
      self.snr               = fields[0]
      self.path_len          = fields[3]
      self.txt_type          = fields[4]
      self.sender_timestamp  = fields[5]
      self.text              = fields[6].decode("utf-8")
    elif text:
      self.text = text

  def __repr__(self):
    return f"{type(self).__name__}({self.text})"

builtins.Message = Message


class ContactMessage(Message):
  
  def __init__(self, fields):
    super().__init__(fields)
    self.pubkey_prefix     = fields[2]

builtins.ContactMessage = ContactMessage


class ChannelMessage(Message):
  
  def __init__(self, fields):
    super().__init__(fields)
    self.channel_idx       = fields[2]

builtins.ChannelMessage = ChannelMessage
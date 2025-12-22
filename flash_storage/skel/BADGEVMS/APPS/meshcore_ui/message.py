import builtins

class Message:

  def __init__(self, fields):
    self.snr               = fields[0]
    self.path_len          = fields[3]
    self.txt_type          = fields[4]
    self.sender_timestamp  = fields[5]
    self.text              = fields[6].decode("utf-8")

  def __repr__(self):
    return f"{type(self).__name__}({self.text})"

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


class SelfMessage(Message):

  def __init__(self, text):
    self.text = text

builtins.SelfMessage = SelfMessage
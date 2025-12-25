import builtins, struct

class Channel:

  def __init__(self, fields):
    self.index    = fields[0]
    self.name     = fields[1].split(b"\0")[0].decode("utf-8")
    self.key      = fields[2]
    self.messages = []

  def __repr__(self):
    return f"Channel({self.name}, {len(self.messages)} msgs)"

  def send(self, text):
    # TODO: enforce max length: 160 - len(advert_name) - 2
    text = text[:140]
    data = struct.pack(f"<BBI{len(text)}s", TXT_TYPE_PLAIN, self.index, 0, text)
    CMD.send(CMD_SEND_CHANNEL_TXT_MSG, data)
    self.messages.append(SelfMessage(text))

builtins.Channel = Channel
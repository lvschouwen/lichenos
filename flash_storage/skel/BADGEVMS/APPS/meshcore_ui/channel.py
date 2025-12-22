import builtins

class Channel:
  
  def __init__(self, fields):
    self.index    = fields[0]
    self.name     = fields[1].split(b"\0")[0].decode("utf-8")
    self.key      = fields[2]

  def __repr__(self):
    return f"Channel({self.name})"

builtins.Channel = Channel
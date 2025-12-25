import builtins

class Contact:

  def __init__(self, fields):
    self.public_key    = fields[0]
    self.adv_type      = fields[1]
    self.flags         = fields[2]
    self.out_path_len  = fields[3]
    self.out_path      = fields[4]
    self.name          = fields[5].split(b"\0")[0].decode("utf-8")
    self.last_advert   = fields[6]
    self.adv_lat       = fields[7]
    self.adv_lon       = fields[8]
    self.lastmod       = fields[9]
    self.messages      = []

  def __repr__(self):
    return f"Contact({self.name}, {len(self.messages)} msgs)"

builtins.Contact = Contact
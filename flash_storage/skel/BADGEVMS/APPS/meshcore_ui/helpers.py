import builtins

def p(text):
  print(f"\033[96m\033[1m[MeshCore UI]\033[0m \033[94m{text}\033[0m")
builtins.p = p

def e(text):
  print(f"\033[96;101m\033[1m[MeshCore UI]\033[93;41m {text}\033[0m")
builtins.e = e

def imp(mod):
  return __import__(f"APPS:[meshcore_ui]{mod}")
builtins.imp = imp

# borrowed from https://github.com/mattytrentini/micropython-hexdump
def hd(buf):
  m = memoryview(buf)
  for i in range(0, len(m), 16):
    line = m[i:i+16]
    print("{:08x}  ".format(i),
      line[:8].hex(" "), "  ",
      line[8:].hex(" ") if len(line) > 8 else "  ",
      " " * 3 * (16-len(line)-1),
      "  |",
      "".join(chr(x) if 31 < x < 127 else "." for x in line),
      "|", sep="")
  print("{:08x}  ".format(len(m)))
builtins.hd = hd

import builtins

class Key:
  SQUARE     = 292
  TRIANGLE   = 293
  CROSS      = 294
  CICLE      = 295
  CLOUD      = 296
  DIAMOND    = 297

  ESC        = 41
  BACKSPACE  = 42

  TAB        = 43
  L_SHIFT    = 225
  R_SHIFT    = 229
  RETURN     = 40
  CTRL       = 224
  SUPER      = 227
  L_ALT      = 226
  R_ALT      = 230

  RIGHT      = 79
  LEFT       = 80
  DOWN       = 81
  UP         = 82

class Mod:
  L_SHIFT = 1
  R_SHIFT = 2
  CTRL    = 64
  L_ALT   = 256
  R_ALT   = 512
  SUPER   = 1024

class Event:
  KEY_DOWN  = 2
  KEY_UP    = 3

builtins.Key = Key
builtins.Mod = Mod
builtins.Event = Event
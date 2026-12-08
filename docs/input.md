# Input service (#633)

Core: `kcore/src/inputsvc.rs` (pure, host-tested). Driver: `kernel/src/input.rs` (#629, raw `Raw::Key` events with an origin).
Wire protocol: `abi/src/svc/input.rs` (#624: Focus, Unfocus, NextEvent; signal then pull).

## Seams

- **Compositor (#632):** one query, the client id that owns focus now (same id space as the connection's `ConnInfo`),
  passed into `InputSvc::feed`, `request` and `poll` on every call. The service never changes the owner. Hold-Esc comes
  back as `Outcome::reclaim` from `poll`; the glue hands it to the compositor ("take focus back to the shell").
- **IPC (#625):** one `request(id, Request, ..)` per IPC_CALL; `closed(id)` from `Services::closed`; every id from
  `take_ready` gets its notification bit signalled (the client then pulls with NextEvent until `Next(None)`).
- **Keymap:** `Keymap::map(chip code) -> Mapped{code (HID usage), text, modifier}`. `PassThrough` names key `n`
  `0xF000 + n` until the badge layout table exists (the matrix positions are hardware facts of the board, first published in BadgeVMS, see NOTICE; the table format is Lichen's own).

## Rules enforced here

- Only the compositor's owner, and only if it asked for focus, gets keys; everyone else gets nothing.
- A key pressed before an app had focus never reaches it, nor its release; every key an app saw go down is released
  before FOCUS_LOST, on Unfocus, and after an overflow of its own queue (queue 16 events per client).
- Esc held 2 s is reclaimed once per hold; a short Esc reaches the app; an Esc within 0.7 s of focus gain is dropped.
- The wire `Key` carries no origin: hand-only consumers (factory-reset combo, developer-mode taps, DANGER confirms) read
  the raw stream (`Origin::is_hand`) before `feed`, so no app can forge or read it.
- Touch events are counted and dropped: the protocol has none and the carrier has no touch controller.

# P7b-2: experimental "local PC feel" pointer mode (deferred, low priority)

Status: not started. Low priority. Do not bring this up unprompted; the user
will raise it when they want it. The user has turned Windows pointer
acceleration ("Enhance pointer precision", EPP) off, so the default mode
already feels right for them.

## What it is

An opt-in, experimental mode where moving into the Windows PC feels like the
local (source) PC instead of the target PC. The default stays "target PC feel"
(design record: `tmtroot/architecture.tmt`, "ポインタの速さ").

## Background (measured)

- Windows applies EPP to injected relative moves: 0.68 -> 2.3 px/count
  depending on speed. Hyprland's virtual pointer is flat (1.0).
- The per-PC speed factor (`pointer: (speed: (<pc>: <factor>))`) is done
  and covers the flat part.

## Approach (decided at design level, not implemented)

1. Read the target's EPP curve (SmoothMouseXCurve/YCurve, MouseSensitivity,
   display scale) read-only; never write OS settings.
2. Invert the curve on the sending side so the effective gain is flat.
3. Correct residual error with hook-position feedback from the target.
4. Exclude raw-input / relative-mouse apps (games): inversion is wrong there.
5. Keep it per-PC and opt-in.

## Steps

- [ ] Design detail in `tmtroot/architecture.tmt` (with the user)
- [ ] Curve reader (Windows env reader, read-only)
- [ ] Inversion stage + tests
- [ ] Feedback correction
- [ ] Game / raw-input exclusion
- [ ] Real-hardware measurement

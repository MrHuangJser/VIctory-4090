# Historical crash locations

[简体中文](../crash-addresses.md) · [Docs](README.md)

Compare module-relative addresses only within matching builds. A location narrows a case; it is neither a cross-version signature nor a repair instruction. Check the launch log, faulting thread and last good present.

## Check by phase

| Historical location | Association | Next check |
|---|---|---|
| `+0x2219650` | Series S and DLAA | Compare another upscaling mode on the same profile |
| `+0x2237178`, `+0x2237320` | Package mount | Verify the data directory and path mapping |
| `+0x1ce6e13` | Startup data check | Check for truncated archives |
| `+0x29defb1` | Corruption despite matching size | Use trusted local integrity results |
| `+0x2215c35`, `+0x23cf683` | Heartbeat timeout | Look back for waits and the last completed queue operation |
| `+0x3e42541` | After the title screen | Unknown; record profile and reproducer |
| `+0x1dac734` | Initialisation | Multiple systems reported it; unresolved |

## Distinguish the watchdogs

The historical heartbeat timeout differs from the host warning after a ten-second wait. The latter logs the stage and device state and keeps waiting. It does not recover the device. See [J112](journal/stability/2026-12-12-freeze.md#j112).

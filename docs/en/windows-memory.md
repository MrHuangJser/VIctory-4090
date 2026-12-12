# Windows commit and VRAM diagnosis

[简体中文](../windows-memory.md) · [Docs](README.md)

Distinguish available system commit, resident process pages and remaining local GPU budget. They are not interchangeable counters.

## Build a time-aligned ledger

Record committed bytes and limit, process working set, dedicated GPU usage and budget, shared GPU memory and event 2004. These read-only queries inspect page files without changing settings.

```powershell
Get-CimInstance Win32_ComputerSystem | Select-Object AutomaticManagedPagefile
Get-CimInstance Win32_PageFileUsage | Select-Object Name, AllocatedBaseSize, CurrentUsage, PeakUsage
```

## Case: 32 GB RAM and an 8 GB GPU

In the historical RTX 3060 Ti case the commit limit was 32,686 MiB without a page file. A retry reached 32,647 MiB committed while 7,620 MiB of physical memory was still available. Lower texture quality alone may not address that limit.

When commit headroom is nearly gone, check paging policy and free storage before repeating the profile. With sufficient commit but little GPU budget, compare Series S, lower output and no frame generation. Do not turn one rig’s threshold into a global setting.

After reboot and paging changes the limit rose to 34,734 MiB, with a sampled peak of 30,716 MiB. The previous allocation failure was passed, but background load changed too. A cutscene still had subtitles without the 3D scene. Successful allocation and correct rendering are distinct checks.

## Isolate variables

Save a separate profile in the GUI and use `victory.exe launch --config <profile.toml>`. Check scene entry, then buildings, characters and textures. Launching on a 4 GB device does not establish sufficient residency.

Compare cold and warm caches separately and record VRAM, commit and p95 by second. Continue with the [memory test plan](memory-optimization-test-plan.md) and [long-run journal](journal/memory/2026-12-07-commit.md).

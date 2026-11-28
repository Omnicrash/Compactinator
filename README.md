# Compactinator

Frees up disk space on Windows by compressing files with the same LZX compression as
`compact /exe:lzx`. Programs read compressed files as usual.

## Use

1. Download `Compactinator.exe` from the latest release and run it. It asks for admin rights.
2. Tick the drives and folders to compress, and press **Compactinate**.
3. Set **Auto-compress** to Daily, Weekly or Monthly to keep them compressed. It runs when the PC
   is idle, at low priority, and stops when you use the PC again.

Each drive's bar shows its used space and, in cyan, the space compression saved.

## What it compresses

- On the Windows drive: only Program Files, Program Files (x86), and every user's AppData and
  Documents. Never Windows itself.
- Other drives: everything, except boot files, virtual machine disks and files in the cloud
  that aren't downloaded.

Files that are already compressed are skipped. Files that don't get smaller are remembered and
left alone until they change.

## Remove

Set Auto-compress to Off, then delete the exe. Settings are in `C:\ProgramData\Compactinator`.
Compressed files stay compressed; `compact /u /s /exe` decompresses them.

## Build

Rust on Windows: `cargo build --release`.

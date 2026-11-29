# Compactinator

Frees up disk space by compressing files the way the file system itself does: LZX on Windows
(the same as `compact /exe:lzx`), LZFSE on a Mac (APFS compression). Programs read compressed
files as usual.

## Use

1. Download from the latest release: `Compactinator.exe` for Windows, `Compactinator-mac.zip` for a
   Mac (Intel and Apple Silicon). It asks for admin rights: on a Mac, each pass asks for your
   password.
2. Tick the drives to compress, and press **Compactinate**.
3. Set **Auto-compress** to Daily, Weekly or Monthly to keep them compressed. It runs when the
   computer is idle, at the lowest priority, and stops when you use it again.

The downloads aren't signed by Microsoft or Apple, so the first time Windows or macOS may warn
about them. On a Mac, right-click the app and choose **Open**.

## What it compresses

- The Windows drive: everything except Windows' own folders (`Windows`, `ProgramData`, recovery
  and boot data), Store and Xbox game folders, hidden folders and files in the drive's root.
- A Mac's startup disk: Applications, and every person's Library and Documents.
- Other drives: everything.

It always skips files that some program has open, links, cloud files that aren't downloaded,
disk images, virtual machine disks, drivers on the Windows drive, and the file types in
**Skipped file types** (videos, unless you change it). Big files are test-compressed in samples
first and left alone when they'd save less than 5% and less than 1 GB. On Windows, files that are
already compressed with a weaker method are compressed again with the stronger one.

On a Mac it also skips locked files, files with access control lists, special flags or
special permissions (setuid, setgid, sticky), files with more than one name (hard links) or a resource
fork, files with attributes macOS can't copy exactly, databases in use, and files of 4 GB or more. A drive where it can't make a private folder
for its copies, or swap two files in one step, is skipped with an error.

## If the computer crashes

On a Mac, each file is compressed into a copy. The copy is compared with the original, written to
the drive, and only then swapped in. If a pass is interrupted, the next one removes leftover
copies. A leftover that could be your only version of a file is kept, and the pass lists the
folder as an error. This is tested by stopping the app partway, not by cutting the power.

On Windows, files are compressed in place by Windows. This hasn't been tested with a crash or a
power cut either. Keep backups of files you can't replace.

## Updates

With **Check for updates at start** ticked, it looks for a newer release when it opens. Updates
are only installed when they carry a valid signature from Compactinator's release key, which is
kept off GitHub.

## Remove

Set Auto-compress to Off, then delete the app. Settings are in `C:\ProgramData\Compactinator` on
Windows, and in `/Users/Shared/Compactinator` and `/Library/Application Support/Compactinator`
on a Mac. Compressed files stay compressed: `compact /u /s /exe` decompresses them on Windows.

## License

MIT. The Mac app also uses
[applesauce-core](https://github.com/Dr-Emann/applesauce), which is GPL-3.0-or-later, so the Mac
download as a whole is GPL-3.0. Its source is this repository.

## Build

Rust. Windows: `cargo build --release`. Mac: `macos/bundle.sh` builds `Compactinator.app`.
`release.sh <version>` builds both, signs them and publishes the release.

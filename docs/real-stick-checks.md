# Checks on a real USB stick

December 19 and 20, 2026. One 256 GB USB stick, formatted by ntfs-ai, with 106 files on it. The program was the
ntfs-ai 0.3.0 command inside the Mac app, run with sudo by `scripts/usb-stick-checks.sh`. The app's own buttons and
password step were not part of this run. Windows 11 in a virtual machine was the judge.

| Check | Result |
|---|---|
| Permissions in Windows | **Failed.** A Windows user without administrator rights could not list, read or delete anything on this stick. Fixed since, see below. |
| Finish a save Windows was cut off in | **Refused, nothing changed.** On this stick Windows kept an older journal (LFS 1.x), which the replay does not take. Windows then finished the save itself. The app offered a repair that could not work; that is fixed after 0.3.0. |
| Undo a batch of 62 changes | Passed. All 106 files had the same checksums as before. |
| Stick cut off while open for changes | Passed. The mount was gone within a second and ntfs-ai said the drive was not finished cleanly. `chkdsk` found no problems, and all 106 files had the same checksums as before. |
| A file saved 5 seconds before the cut | It was there with its full size. Its content was not compared. |
| Mac put to sleep with the stick open | Not run. |

The stick was cut off by handing it to the virtual machine, which takes it away from the Mac at once.

## Permissions, after the fix

December 20, 2026, in the same Windows 11, as a user without administrator rights, on 128 MB disk images and not on
the stick. Each time: read a file saved on the Mac, add to it, rename it, delete it, make a new one beside it.

| Drive | Result |
|---|---|
| Formatted by ntfs-ai with the fix | All passed, at the top of the drive and two folders down. The permissions are the same as on a drive Windows 11 formatted. |
| Formatted and filled by 0.3.0, then `fix-permissions` | All passed. |
| Formatted by a Windows that lets users read and add, but not change what others made (a Windows test image) | Reading passed. Changing, renaming and deleting were refused, as that drive's own permissions say. |

`chkdsk` found no problems on any of them.

The stick itself was then corrected with `fix-permissions` from 0.4.0: 113 files and folders changed, the volume check
found no problems, and all 106 files had the same checksums as before. It was not opened in Windows again after that.

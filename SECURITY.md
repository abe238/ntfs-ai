# Security

`ntfs-ai` writes to disks, so a bug that can damage a volume or write to the wrong drive is treated as a
security issue.

Report one privately through GitHub: **Security > Report a vulnerability** on this repository. Include
the `ntfs-ai` version, the command you ran, and if you can, the volume's metadata from
`ntfsclone --metadata --save-image` (it holds file names but no file contents).

You will get a reply within a week. Please do not open a public issue for a problem that could damage
someone's data until a fix is released.

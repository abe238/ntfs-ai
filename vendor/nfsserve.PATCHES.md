# Local changes to vendor/nfsserve

Vendored from nfsserve 0.11.0 (crates.io, https://github.com/huggingface/nfsserve),
BSD-3-Clause (see vendor/nfsserve/LICENSE).

1. `ALLOWED_UID` (src/lib.rs, src/rpcwire.rs): when set, every NFS and MOUNT
   call must carry AUTH_UNIX credentials for that uid or root; others get
   AUTH_ERROR (AUTH_TOOWEAK). `ntfs-ai mount` sets it to the user who ran it, so
   other accounts on the machine cannot use the mount's port.
2. FSINFO/PATHCONF report `case_insensitive: true` (src/nfs_handlers.rs), as
   NTFS names ignore case.
3. SETATTR with a guard time that does not match returns after its
   NFS3ERR_NOT_SYNC reply (src/nfs_handlers.rs). It went on to make the change
   the guard was there to prevent, and sent a second reply.

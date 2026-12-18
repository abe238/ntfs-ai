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
4. Listings (src/vfs.rs, src/nfs_handlers.rs): each entry has a cookie of its own,
   where the fileid served as one and two hard links shared it. READDIR starts after
   the cookie it is given; it always sent the first page. An entry whose attributes
   cannot be read is sent without them (`DirEntry::attr` is an Option). A page too
   small for one entry gets NFS3ERR_TOOSMALL, and one under 128 bytes no longer
   wraps around to no limit at all.
5. Sizes on the wire (src/rpcwire.rs, src/xdr.rs, src/nfs_handlers.rs): a call of more
   than 1 MiB and its headers, a list longer than the protocol has, and a READ of
   more than the 1 MiB that FSINFO allows are refused or cut before memory is set
   aside for them. It was up to 2 GB for four bytes, from anyone who could connect.
6. Connections (src/tcp.rs): one that fails as it is accepted no longer ends the server
   or panics. Only this computer may connect.
7. FSSTAT tells the size and free space that the file system gives (`space`, src/vfs.rs),
   where it always said 1 TiB.
8. `serve_stream` (src/tcp.rs): serves one client on a stream of any kind that the caller
   has let in. ntfs-ai listens on a Unix socket on a Mac. `process_socket` and
   `write_fragment` (src/rpcwire.rs) take any stream in place of a TCP one.
9. Repeated calls (src/replies.rs, src/rpcwire.rs; transaction_tracker.rs is gone): a call that
   changes something is carried out once, and its repeats get the first answer, on any connection.
   Repeats were dropped on the same connection and carried out again on a new one, where a REMOVE
   sent again could delete the file that took the name since. Reads are simply answered again.

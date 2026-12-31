.. SPDX-License-Identifier: GPL-2.0

Large user extended attributes (RFC)
====================================

Use disposable test filesystems only. The feature number and type codes
below are local to this experiment. There is no upgrade or downgrade path.

An inline xattr shares a single key with its name. For example, the suffix
of ``user.test`` takes four bytes, leaving room for 1992 bytes. The Linux
API allows a single value of up to 65536 bytes.

The formatter's ``--experimental_large_xattrs`` switch sets incompatible
feature bit 63 on a new filesystem. It requires btree nodes of at least
256 KiB. With the defaults the feature stays clear and an oversized write
still returns ERANGE. Mounting, copying files and running fsck do not
enable it. A kernel or tool without the feature must reject the test image
before replay, including on a read-only open.

Representation
--------------

Values that fit keep their original encoding. ACLs, security labels,
trusted attributes and inode options are unchanged. For a larger
``user.*`` value the xattrs btree contains these records on the owning inode:

* Type 254 has the original suffix and uses the ordinary user namespace
  for hashing and name comparison. Its 12 bytes are the logical length
  (little-endian u32) and the XXH64 checksum of the complete value
  (little-endian u64, seed zero).
* Type 255 has a one-byte chunk number (1 through 38) followed by the
  suffix. It uses its own namespace for hashing. Each chunk except the
  last holds 1728 bytes. This fits a key even with a 250-byte suffix.

No byte string inside an inline value has special meaning. A size query
reads the first record alone. Listing walks the xattrs tree, skips chunks
and emits the name once. A full read verifies each length and the aggregate
checksum. A missing chunk or a mismatch returns EIO. This also detects a stale
chunk inherited from an older snapshot when a newer record is lost.
Snapshot cleanup can move individual keys, so the snapshot numbers of the
records need not be identical.

The existing restartable transaction covers the inode, the logical entry
and all chunk insertions, replacements and deletions. Create/replace
conditions are applied to the logical name. A shrink removes obsolete
chunks, including all of them on return to inline storage. Snapshot
visibility, hash collisions and inode teardown use the existing paths.
There is no auxiliary inode to reclaim or reconnect to lost+found.

Costs and limitations
---------------------

The largest value adds 38 keys and journals the full payload as metadata.
All updates may hit one leaf. A 64 KiB leaf hit the transaction allocation
limit in testing. With 256 KiB nodes the maximum update occupies less
than half a leaf. Replacing a small user attribute on an enabled filesystem
also checks whether the old entry had chunks.

The checker verifies each chunk against its owner and each owner against
its chunks. It reports inconsistency and stops without choosing data to
discard. This prototype does not implement quota charging for the new
metadata, general named streams, or resource forks larger than the Linux
xattr limit. Quota policy and sustained write amplification need review
before proposing a permanent format.

Testing
-------

Run ``cargo test -p bcachefs-kernel --lib posix::xattr``. For the syscall
test, use a guest with the matching module and tools. Create a fresh
image and mount it with a loop device. For example::

    cd "$(mktemp -d)"
    truncate -s 2G test.img
    bcachefs format --experimental_large_xattrs test.img
    mkdir mnt
    mount -t bcachefs -o loop test.img mnt

Use this check on the mounted test image::

    python3 - <<'PY'
    import errno, os
    name = 'user.test'
    data = bytes(range(256)) * 256
    with open('mnt/test', 'xb') as f:
        fd = f.fileno()
        os.setxattr(fd, name, b'', os.XATTR_CREATE)
        for n in (1992, 1993, 3456, 3457, 65535, 65536, 4096, 0, 65536):
            os.setxattr(fd, name, data[:n], os.XATTR_REPLACE)
            assert os.getxattr(fd, name) == data[:n]
            assert [k for k in os.listxattr(fd) if k.startswith('user.')] == [name]
        try:
            os.setxattr(fd, name, b'bad', os.XATTR_CREATE)
        except OSError as e:
            assert e.errno == errno.EEXIST
        else:
            raise AssertionError('duplicate create succeeded')
        assert os.getxattr(fd, name) == data
        os.fsync(fd)
    PY
    umount mnt
    bcachefs fsck -Kfn test.img
    mount -t bcachefs -o loop,ro test.img mnt
    python3 -c "import os; assert os.getxattr('mnt/test', 'user.test') == bytes(range(256))*256"
    umount mnt

For a collision test, format with ``--str_hash=crc32c``. The suffixes
``vwdiaqaxsspk`` and ``hmndrhqpqzyi`` have equal CRC32C for any common
prefix. This exercises collisions in the logical entry and in every
chunk. Set both to different large values, remove the first, verify the
second, recreate the first, then shrink the second and verify both.

Repeat the boundary test without the switch on a separate image. For the same name, 1992
bytes must succeed, 1993 must fail with ERANGE and the old bytes must
survive. Check that an unmodified kernel can still mount this image.

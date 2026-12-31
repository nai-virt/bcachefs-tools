.. SPDX-License-Identifier: GPL-2.0

Large extended attributes
=========================

Proposal for discussion. No feature bit, key type or command line option
has been allocated.

An application can lose metadata when copying a file to bcachefs because
one attribute exceeds the space in a key. The goal is to store an ordinary
Linux ``user.*`` value of up to 65,536 bytes with the existing xattr calls.
The unit of replacement is the entire value. Named streams, partial writes
and new namespaces are separate problems.

Compatibility
-------------

Keep the current format and behaviour on existing filesystems and on new
filesystems made with the defaults. An oversized write still fails with
``ERANGE``. Neither mounting, copying a file, running fsck nor attempting a
write should enable a feature. Keep the copy tool's existing diagnostic.

For initial testing, allow explicit opt-in at format time only. External
values require an incompatible feature outside both ``SbFeatures::ALL``
and ``SbFeatures::ALWAYS``. Older kernels and tools must reject such a
filesystem before replay or repair, even for a read-only mount. Agree on
the encoding and feature allocation upstream before creating persistent
images. An implementation that cannot guarantee this should stay off disk.

One name, one entry
--------------------

Keep every value that fits in its existing inline representation. Use the
current size calculation in ``Xattr::new`` so that name length and alignment
are accounted for. Empty values remain distinct from absent attributes.
ACLs, security labels and inode options keep their current paths.

For an oversized value, consider a distinct key type in the same xattrs
btree. Keep the same namespace, name, hash and collision rules. The entry
would contain a logical length wide enough for 65,536 and a stable reference
to an immutable value stored using existing extent I/O. All byte strings
remain legal inline values. No byte prefix or user-visible name is reserved.
Listing names and asking for a size should only read the entry.

The main design question is whether an internal inode can own those extents
without introducing a second lifetime model. It must be unreachable by
pathname and file handle, and charged to the owner. In particular, repair
must never reconnect it into the namespace. If the existing orphan and
snapshot machinery cannot provide that, revisit the representation before
adding another allocator or a garbage collector.

Atomic replacement
------------------

1. Prepare any new external data outside the restartable metadata
   transaction. A crash before publication must leave it reclaimable.
   Order data writes before the reference can become durable.
2. In the final transaction, recheck the name and create/replace conditions.
   Commit the entry, ownership transfer and inode update together, preserving
   the snapshot rule in ``set_trans``. Retrying the transaction must neither
   duplicate a value nor lose the previous reference.
3. A reader must hold the selected value through the read. Replacement,
   removal and final unlink can release storage only after readers and
   snapshots have let go. Replacing a large value with one that fits restores
   the inline form.

Checks before enabling writes
-----------------------------

* Compare old and new tools and kernels on default images. Check the exact
  size boundary for short and long names, error codes, unchanged bytes after
  rejected replacement and unchanged feature bits after remount.
* On opt-in images, test both directions across the inline boundary, 65,535
  and 65,536 bytes, create and replace flags, hash collisions, hard links,
  snapshot isolation, quota exhaustion and concurrent reads.
* Interrupt each publication step, replay the journal and run fsck. Verify
  a complete old or new value, no leaked storage and no exposed internal
  files. Test malformed lengths and stale references in the offline checker.
* Compare small-attribute latency and I/O counts with the current code.
  Check that size queries and listing need no external data reads.

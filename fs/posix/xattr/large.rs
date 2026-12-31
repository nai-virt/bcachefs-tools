// SPDX-License-Identifier: GPL-2.0

//! A large user xattr occupies its usual hash slot (a little-endian u32
//! length and u64 XXH64) and one USER_PART slot per chunk. Its name starts
//! with a nonzero, one-based chunk number. All keys belong to the same
//! inode and are changed in the same transaction as its ctime.

use super::*;
use crate::os::checksum::{Checksum, Xxh64};
use crate::util::errno::Errno;

const MAX_VALUE: usize = 65536;
const MAX_NAME: usize = 255 - b"user.".len();
const PART: usize = 1728;

// Snapshot cleanup can move keys individually. Check the assembled value
// instead of requiring all of its pieces to have identical snapshot IDs.
struct Head {
    len: usize,
    checksum: u64,
}

impl Head {
    fn decode(bytes: &[u8]) -> Option<Self> {
        let (len, checksum) = bytes.split_at_checked(4)?;
        Some(Self {
            len: u32::from_le_bytes(len.try_into().ok()?) as usize,
            checksum: u64::from_le_bytes(checksum.try_into().ok()?),
        })
    }

    fn encode(&self) -> [u8; 12] {
        let mut bytes = [0; 12];
        bytes[..4].copy_from_slice(&(self.len as u32).to_le_bytes());
        bytes[4..].copy_from_slice(&self.checksum.to_le_bytes());
        bytes
    }
}

pub(super) fn valid(ty: XattrType, name: &[u8], data: &[u8]) -> bool {
    match ty {
        XattrType::USER_LARGE =>
            (1..=MAX_NAME).contains(&name.len()) &&
            Head::decode(data).is_some_and(|h| h.len <= MAX_VALUE && !fits(name.len(), h.len)),
        XattrType::USER_PART =>
            (2..=MAX_NAME + 1).contains(&name.len()) &&
            (1..=MAX_VALUE.div_ceil(PART)).contains(&(name[0] as usize)) &&
            (1..=part_len(MAX_VALUE, name[0] as usize - 1)).contains(&data.len()),
        _ => false,
    }
}

fn part_len(len: usize, i: usize) -> usize {
    len.saturating_sub(i * PART).min(PART)
}

fn part_name<'a>(buf: &'a mut [u8; MAX_NAME + 1], name: &[u8], i: usize) -> &'a OsStr {
    let buf = &mut buf[..1 + name.len()];
    buf[0] = (i + 1) as u8;
    buf[1..].copy_from_slice(name);
    OsStr::from_bytes(buf)
}

pub(super) fn read(
    t:         &TransAttempt<'_>,
    hash_info: &HashInfo<'_>,
    inum:      SubvolInum,
    name:      &OsStr,
    head:      &[u8],
    buffer:    Option<&mut [u8]>,
) -> Result<usize, BchError> {
    let head = Head::decode(head).ok_or(Errno::EIO)?;
    let len = head.len;
    let Some(buf) = buffer else { return Ok(len) };
    let buf = buf.get_mut(..len).ok_or(Errcode::ERANGE_xattr_get_buf)?;
    let snapshot = subvolume::lookup_live(t, inum.subvol)?.snapshot();
    if !walk(t, hash_info, inum, snapshot, name.as_bytes(), head, Some(buf))? {
        return Err(Errno::EIO.into());
    }
    Ok(len)
}

// fsck walks the same keys as getxattr, without allocating a value buffer.
fn walk(
    t:          &TransAttempt<'_>,
    hash_info:  &HashInfo<'_>,
    inum:       SubvolInum,
    snapshot:   u32,
    name:       &[u8],
    head:       Head,
    mut buffer: Option<&mut [u8]>,
) -> Result<bool, BchError> {
    let mut tmp = [0; MAX_NAME + 1];
    let mut checksum = Xxh64::new(0);
    for i in 0..head.len.div_ceil(PART) {
        let key = XattrKey { ty: XattrType::USER_PART, name: part_name(&mut tmp, name, i) };
        let mut iter = BtreeIter::uninit(t.trans());
        let k = str_hash::lookup_in_snapshot::<Xattrs>(t, &mut iter, hash_info, inum,
                    &key, BtreeIterFlags::empty(), snapshot).found()?;
        let Some(k) = k else { return Ok(false) };
        let data = value(k);
        if data.len() != part_len(head.len, i) {
            return Ok(false);
        }
        checksum.update(data);
        if let Some(buf) = buffer.as_deref_mut() {
            buf[i * PART..][..data.len()].copy_from_slice(data);
        }
    }
    Ok(checksum.finalize() == head.checksum)
}

/// Check in both directions: a missing chunk and a chunk left behind by
/// a removal or shrink. Never substitute the live subvolume for the
/// snapshot being checked.
pub(in crate::posix) fn consistent(
    t:         &TransAttempt<'_>,
    hash_info: &HashInfo<'_>,
    k:         BkeySC<'_, Xattr<Validated>>,
) -> Result<bool, BchError> {
    let inum = SubvolInum { subvol: 0, inum: k.k.p.inode };
    let snapshot = k.k.p.snapshot;
    let x = k.v();
    match x.ty() {
        XattrType::USER_LARGE => {
            let head = Head::decode(x.value()).ok_or(Errno::EIO)?;
            walk(t, hash_info, inum, snapshot, x.name(), head, None)
        }
        XattrType::USER_PART => {
            let (index, name) = x.name().split_first().ok_or(Errno::EIO)?;
            let key = XattrKey { ty: XattrType::USER, name: OsStr::from_bytes(name) };
            let mut iter = BtreeIter::uninit(t.trans());
            let head = str_hash::lookup_in_snapshot::<Xattrs>(t, &mut iter, hash_info, inum,
                        &key, BtreeIterFlags::empty(), snapshot).found()?;
            let Some(head) = head.filter(|h| h.v().ty() == XattrType::USER_LARGE)
                else { return Ok(false) };
            let len = Head::decode(value(head)).ok_or(Errno::EIO)?.len;
            Ok(x.value().len() == part_len(len, *index as usize - 1))
        }
        _ => Ok(true),
    }
}

pub(super) fn update(
    t:         &TransAttempt<'_>,
    inum:      SubvolInum,
    hash_info: &HashInfo<'_>,
    name:      &OsStr,
    new:       Option<&[u8]>,
    flags:     i32,
) -> Result<(), BchError> {
    let user = XattrType::USER;
    let parts = new.filter(|v| !fits(name.as_bytes().len(), v.len()));
    if let Some(v) = parts {
        if v.len() > MAX_VALUE || !(1..=MAX_NAME).contains(&name.as_bytes().len()) {
            return Err(t.fs().err(Errcode::ERANGE_xattr_set_too_big));
        }
    }

    // Only a successful overwrite or removal can leave a tail to delete.
    let mut old_count = 0;
    if flags & XATTR_CREATE == 0 {
        let mut iter = BtreeIter::uninit(t.trans());
        let old = str_hash::lookup::<Xattrs>(t, &mut iter, hash_info, inum,
                    &XattrKey { ty: user, name }, BtreeIterFlags::INTENT).found()?;
        if let Some(k) = old.filter(|k| k.v().ty() == XattrType::USER_LARGE) {
            old_count = Head::decode(value(k)).ok_or(Errno::EIO)?.len.div_ceil(PART);
        }
    }

    if let Some(v) = parts {
        let head = Head {
            len: v.len(),
            checksum: Xxh64::new(0).chain_update(v).finalize(),
        }.encode();
        set_single(t, inum, hash_info, name, Some(&head), XattrType::USER_LARGE, flags)?;
    } else {
        set_single(t, inum, hash_info, name, new, user, flags)?;
    }

    let mut tmp = [0; MAX_NAME + 1];
    let mut chunks = parts.unwrap_or_default().chunks(PART);
    for i in 0..old_count.max(chunks.len()) {
        let name = part_name(&mut tmp, name.as_bytes(), i);
        let ty = XattrType::USER_PART;
        let ret = match chunks.next() {
            Some(v) => set_key(t, inum, hash_info, name, v, ty,
                               if i < old_count { XATTR_REPLACE } else { XATTR_CREATE }),
            None => str_hash::delete::<Xattrs>(t, hash_info, inum, &XattrKey { ty, name }),
        };
        ret.found()?.ok_or(Errno::EIO)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::SbFeatures;

    #[test]
    fn opt_in_only() {
        assert!(!SbFeatures::ALL.contains(SbFeatures::large_xattrs));
        assert!(!SbFeatures::ALWAYS.contains(SbFeatures::large_xattrs));
        assert!(SbFeatures::all().contains(SbFeatures::large_xattrs));
        assert!(!SbFeatures::all().contains(SbFeatures::of(SbFeature(62))));
    }

    fn header(len: usize) -> [u8; 12] {
        Head { len, checksum: 0 }.encode()
    }

    #[test]
    fn inline_boundary_depends_on_the_name() {
        for n in [1, 4, 22, MAX_NAME] {
            let name = &[b'a'; MAX_NAME][..n];
            let max = 1996 - n;
            assert!(fits(n, max));
            assert!(!fits(n, max + 1));
            assert!(!valid(XattrType::USER_LARGE, name, &header(max)));
            assert!(valid(XattrType::USER_LARGE, name, &header(max + 1)));
        }
        assert!(fits(MAX_NAME + 1, PART));
    }

    #[test]
    fn header_encoding() {
        let h = Head { len: 65536, checksum: 0x8877665544332211 };
        let bytes = [0, 0, 1, 0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        assert_eq!(h.encode(), bytes);
        let decoded = Head::decode(&bytes).unwrap();
        assert_eq!((decoded.len, decoded.checksum), (h.len, h.checksum));
    }

    #[test]
    fn record_bounds() {
        let head = XattrType::USER_LARGE;
        let part = XattrType::USER_PART;
        assert!(!valid(head, b"a", &[0; 3]));
        assert!(!valid(head, b"a", &header(65537)));
        assert!(valid(head, b"a", &header(65536)));
        assert!(!valid(head, b"", &header(65536)));
        assert!(!valid(part, b"\0a", &[1]));
        assert!(!valid(part, b"\x01", &[1]));
        assert!(!valid(part, b"\x01a", &[]));
        assert!(!valid(part, b"\x01a", &[1; PART + 1]));
        let mut buf = [0; MAX_NAME + 1];
        let last = MAX_VALUE.div_ceil(PART) - 1;
        let name = part_name(&mut buf, b"a", last).as_bytes();
        assert!(valid(part, name, &[1; MAX_VALUE % PART]));
        assert!(!valid(part, name, &[1; MAX_VALUE % PART + 1]));
        assert!(!valid(part, part_name(&mut buf, b"a", last + 1).as_bytes(), &[1]));
    }
}

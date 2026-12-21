//! The security descriptor a new file or folder gets, and its place in
//! `$Secure`. [MacOS-NTFS-Writer patch 27]
//!
//! Windows gives a new item what its folder's inheritable entries say
//! ([MS-DTYP] 2.5.3.4), and keeps each distinct descriptor once, in
//! `$Secure`: the bytes in `$SDS`, found by hash through `$SDH` and by
//! security id through `$SII`. This does the same.

use crate::attr_io::{self, AttrType};
use crate::block_io::BlockIo;
use crate::error::{Error, Kind};
use crate::mkfs::{stream, ROOT_SD};
use crate::sds::{sdh_hash, SDS_HEADER_LEN, SDS_MIRROR_GAP};
use crate::security_descriptor::SecurityDescriptor;
use crate::view_index;

/// `$Secure` is MFT record 9 on every NTFS 3.x volume.
const SECURE_RECORD: u64 = 9;
/// No descriptor Windows stores is longer: a DACL is at most 64 KiB.
const LONGEST_DESCRIPTOR: usize = 0x20000;
/// The first id a volume hands out.
const FIRST_ID: u32 = 0x100;

const OBJECT_INHERIT: u8 = 0x01;
const CONTAINER_INHERIT: u8 = 0x02;
const NO_PROPAGATE: u8 = 0x04;
const INHERIT_ONLY: u8 = 0x08;
const INHERITED: u8 = 0x10;

const FULL_CONTROL: u32 = 0x001F_01FF;
/// S-1-5-18, SYSTEM.
const SYSTEM: &[u8] = &[1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0];
/// S-1-5-32-544, BUILTIN\Administrators: the owner of what this crate
/// creates, since no Windows account created it.
const ADMINISTRATORS: &[u8] = &[1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 0x20, 2, 0, 0];
/// S-1-3-0 and S-1-3-1, which stand for whoever creates the child.
const CREATOR_OWNER: &[u8] = &[1, 1, 0, 0, 0, 0, 0, 3, 0, 0, 0, 0];
const CREATOR_GROUP: &[u8] = &[1, 1, 0, 0, 0, 0, 0, 3, 1, 0, 0, 0];

/// The file rights the generic bits of `mask` stand for ([MS-DTYP] 2.4.3).
fn map_generic(mask: u32) -> u32 {
    let mut out = mask & 0x0FFF_FFFF;
    for (bit, rights) in [
        (0x8000_0000, 0x0012_0089), // read
        (0x4000_0000, 0x0012_0116), // write
        (0x2000_0000, 0x0012_00A0), // execute
        (0x1000_0000, FULL_CONTROL),
    ] {
        if mask & bit != 0 {
            out |= rights;
        }
    }
    out
}

fn push_ace(aces: &mut Vec<u8>, kind: u8, flags: u8, mask: u32, sid: &[u8]) {
    aces.extend_from_slice(&[kind, flags]);
    aces.extend_from_slice(&((8 + sid.len()) as u16).to_le_bytes());
    aces.extend_from_slice(&mask.to_le_bytes());
    aces.extend_from_slice(sid);
}

/// A self-relative descriptor owned by Administrators with the `count`
/// entries in `aces`; `None` when they do not fit an ACL.
fn descriptor(control: u16, aces: &[u8], count: u16) -> Option<Vec<u8>> {
    let acl_len = u16::try_from(8 + aces.len()).ok()?;
    let owner = 20 + u32::from(acl_len);
    let mut sd = vec![1, 0];
    sd.extend_from_slice(&control.to_le_bytes());
    for offset in [owner, owner + ADMINISTRATORS.len() as u32, 0, 20] {
        sd.extend_from_slice(&offset.to_le_bytes());
    }
    sd.extend_from_slice(&[2, 0]);
    sd.extend_from_slice(&acl_len.to_le_bytes());
    sd.extend_from_slice(&count.to_le_bytes());
    sd.extend_from_slice(&[0, 0]);
    sd.extend_from_slice(aces);
    sd.extend_from_slice(ADMINISTRATORS);
    sd.extend_from_slice(ADMINISTRATORS);
    Some(sd)
}

/// SYSTEM and Administrators only: what a folder with nothing to inherit
/// gives, and the answer whenever its entries cannot be followed exactly,
/// so that a child is never open to more people than Windows would allow.
fn private_descriptor() -> Vec<u8> {
    let mut aces = Vec::new();
    push_ace(&mut aces, 0, 0, FULL_CONTROL, ADMINISTRATORS);
    push_ace(&mut aces, 0, 0, FULL_CONTROL, SYSTEM);
    descriptor(0x8004, &aces, 2).expect("two entries fit")
}

/// The descriptor of a new child of a folder whose descriptor is `parent`.
pub(crate) fn inherit(parent: &[u8], is_dir: bool) -> Vec<u8> {
    inherited(parent, is_dir).unwrap_or_else(private_descriptor)
}

fn inherited(parent: &[u8], is_dir: bool) -> Option<Vec<u8>> {
    let acl = SecurityDescriptor::parse(parent).ok()?.dacl()?;
    let mut aces = Vec::new();
    let mut count = 0u16;
    for ace in acl.aces() {
        let passes_on = ace.flags & (OBJECT_INHERIT | CONTAINER_INHERIT);
        if passes_on == 0 {
            continue;
        }
        // Allow and deny. Leaving another kind out could drop a denial.
        if ace.ace_type > 1 {
            return None;
        }
        let fields = ace.fields().ok()??;
        let sid = fields.sid.as_bytes();
        let real_sid = if sid == CREATOR_OWNER || sid == CREATOR_GROUP { ADMINISTRATORS } else { sid };
        let mask = map_generic(fields.mask);
        let mut push = |flags: u8, mask: u32, sid: &[u8]| {
            push_ace(&mut aces, ace.ace_type, flags | INHERITED, mask, sid);
            count = count.checked_add(1)?;
            Some(())
        };
        if !is_dir {
            if passes_on & OBJECT_INHERIT != 0 {
                push(0, mask, real_sid)?;
            }
            continue;
        }
        let keeps = if ace.flags & NO_PROPAGATE != 0 { 0 } else { passes_on };
        if passes_on & CONTAINER_INHERIT == 0 {
            // For the files in it only: carried along, without effect here.
            if keeps != 0 {
                push(keeps | INHERIT_ONLY, fields.mask, sid)?;
            }
        } else if keeps != 0 && (mask != fields.mask || real_sid != sid) {
            // One entry for this folder, and the original for its children.
            push(0, mask, real_sid)?;
            push(keeps | INHERIT_ONLY, fields.mask, sid)?;
        } else {
            push(keeps, mask, real_sid)?;
        }
    }
    if count == 0 {
        return None;
    }
    descriptor(0x8404, &aces, count)
}

/// Where a `$SII` or `$SDH` entry says its descriptor is.
struct Place {
    hash: u32,
    id: u32,
    offset: u64,
    size: u32,
}

impl Place {
    fn parse(data: &[u8]) -> Result<Self, Error> {
        let b: &[u8; 20] = data
            .get(..20)
            .and_then(|b| b.try_into().ok())
            .ok_or_else(|| Error::io("a $Secure index entry shorter than 20 bytes"))?;
        let u32_at = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        Ok(Self {
            hash: u32_at(0),
            id: u32_at(4),
            offset: u64::from(u32_at(8)) | u64::from(u32_at(12)) << 32,
            size: u32_at(16),
        })
    }

    /// The same 20 bytes head the entry in `$SDS` and are both indexes' data.
    fn bytes(&self) -> [u8; 20] {
        let mut b = [0; 20];
        b[0..4].copy_from_slice(&self.hash.to_le_bytes());
        b[4..8].copy_from_slice(&self.id.to_le_bytes());
        b[8..16].copy_from_slice(&self.offset.to_le_bytes());
        b[16..20].copy_from_slice(&self.size.to_le_bytes());
        b
    }

    fn sdh_key(&self) -> [u8; 8] {
        let mut key = [0; 8];
        key[..4].copy_from_slice(&self.hash.to_le_bytes());
        key[4..].copy_from_slice(&self.id.to_le_bytes());
        key
    }
}

/// The verified descriptor at `place`: its primary copy, else its mirror.
fn descriptor_at_io<T: BlockIo + ?Sized>(io: &mut T, place: &Place) -> Result<Option<Vec<u8>>, Error> {
    let len = place.size as usize;
    if len <= SDS_HEADER_LEN as usize || len > LONGEST_DESCRIPTOR {
        return Ok(None);
    }
    for at in [Some(place.offset), place.offset.checked_add(SDS_MIRROR_GAP)].into_iter().flatten() {
        let entry =
            crate::read::read_attribute_range(io, SECURE_RECORD, AttrType::Data, Some(stream::SDS), at, len)?;
        if entry.len() == len && entry[..20] == place.bytes() && sdh_hash(&entry[20..]) == place.hash {
            return Ok(Some(entry[20..].to_vec()));
        }
    }
    Ok(None)
}

/// The descriptor of the folder `path`: its own attribute, as Windows
/// formats a root, else the one its security id names. `None` when it has
/// neither; an id that names nothing is corruption, and an error. A folder
/// with the descriptor for system files counts as having the one it should
/// have got: see [`system_security_id_io`].
fn folder_descriptor_io<T: BlockIo + ?Sized>(io: &mut T, path: &str) -> Result<Option<Vec<u8>>, Error> {
    let record = crate::read::resolve_path(io, path)?;
    if let Some(own) =
        crate::read::read_attribute_value_if_present(io, record, AttrType::SecurityDescriptor, None)?
    {
        return Ok(Some(own));
    }
    if has_system_security_id_io(io, record)? {
        return due_descriptor_io(io, path, true).map(Some);
    }
    let id = match crate::write::read_security_id_io(io, path)? {
        None | Some(0) => return Ok(None),
        Some(id) => id,
    };
    let found = view_index::listed_data_io(io, SECURE_RECORD, stream::SII, &id.to_le_bytes())?;
    let Some(place) = found.map(|data| Place::parse(&data)).transpose()? else {
        return Err(Error::refused(format!(
            "parent security id {id:#x} names no descriptor in $Secure:$SII"
        )));
    };
    match descriptor_at_io(io, &place)? {
        Some(sd) if place.id == id => Ok(Some(sd)),
        _ => Err(Error::refused(format!(
            "parent security id {id:#x}: its descriptor in $Secure:$SDS is damaged"
        ))),
    }
}

/// The security id for a new child of the folder `parent_path`, its
/// descriptor put in `$Secure` first when the volume does not have it yet.
pub(crate) fn child_security_id_io<T: BlockIo + ?Sized>(
    io: &mut T,
    parent_path: &str,
    is_dir: bool,
) -> Result<u32, Error> {
    let sd = child_descriptor_io(io, parent_path, is_dir)?;
    store_io(io, &sd)
}

fn child_descriptor_io<T: BlockIo + ?Sized>(io: &mut T, parent: &str, is_dir: bool) -> Result<Vec<u8>, Error> {
    Ok(folder_descriptor_io(io, parent)?.map_or_else(private_descriptor, |p| inherit(&p, is_dir)))
}

/// What the root, or a file or folder below it, gets when it is made.
fn due_descriptor_io<T: BlockIo + ?Sized>(io: &mut T, path: &str, is_dir: bool) -> Result<Vec<u8>, Error> {
    let path = path.trim_matches('/');
    if path.is_empty() {
        return Ok(ROOT_SD.to_vec());
    }
    let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
    child_descriptor_io(io, &format!("/{parent}"), is_dir)
}

/// The security id of `$MFT`, whose descriptor is for system files. Windows
/// gives it to nothing else; earlier versions of this crate gave it to the
/// root of a volume they formatted and to what they made in a root.
pub fn system_security_id_io<T: BlockIo + ?Sized>(io: &mut T) -> Result<Option<u32>, Error> {
    Ok(crate::write::read_security_id_of_record_io(io, 0)?.filter(|&id| id != 0))
}

fn has_system_security_id_io<T: BlockIo + ?Sized>(io: &mut T, record: u64) -> Result<bool, Error> {
    let system = system_security_id_io(io)?;
    Ok(system.is_some() && crate::write::read_security_id_of_record_io(io, record)? == system)
}

/// Give the root, or a file or folder below it, the descriptor it would get
/// if it were made now, when it has the one for system files. `false`, and
/// nothing written, when it has any other.
fn replace_system_security_id_io<T: BlockIo + ?Sized>(io: &mut T, path: &str) -> Result<bool, Error> {
    let record = crate::read::resolve_path(io, path)?;
    if !has_system_security_id_io(io, record)? {
        return Ok(false);
    }
    crate::write::refuse_metafile_io(io, record, &format!("new permissions for {path}"))?;
    let is_dir = crate::read::read_stat(io, record)?.is_dir;
    let sd = due_descriptor_io(io, path, is_dir)?;
    let id = store_io(io, &sd)?;
    crate::write::put_security_id_io(io, record, id)?;
    Ok(true)
}

/// [`replace_system_security_id_io`] for each of `paths`, folders before what
/// is in them. How many it changed.
pub fn replace_system_security_ids(volume: &std::path::Path, paths: &[String]) -> Result<usize, Error> {
    if paths.is_empty() {
        return Ok(0);
    }
    let mut io = crate::write::open_for_write(volume)?;
    let mut changed = 0;
    for path in paths {
        let done = replace_system_security_id_io(&mut io, path)
            .map_err(|e| e.context(&format!("{path} ({changed} changed before it; it is safe to run this again)")))?;
        changed += usize::from(done);
    }
    io.sync()?;
    Ok(changed)
}

/// The security id of `sd` on this volume, added when it is not there yet.
pub(crate) fn store_io<T: BlockIo + ?Sized>(io: &mut T, sd: &[u8]) -> Result<u32, Error> {
    match find_io(io, sd)? {
        Some(id) => Ok(id),
        None => insert_io(io, sd),
    }
}

/// The id under which `$Secure` already holds exactly `sd`.
fn find_io<T: BlockIo + ?Sized>(io: &mut T, sd: &[u8]) -> Result<Option<u32>, Error> {
    let hash = sdh_hash(sd).to_le_bytes();
    for (key, _) in view_index::listed_keys_io(io, SECURE_RECORD, stream::SDH)? {
        if key.len() != 8 || key[..4] != hash {
            continue;
        }
        let Some(data) = view_index::listed_data_io(io, SECURE_RECORD, stream::SDH, &key)? else {
            continue;
        };
        let place = Place::parse(&data)?;
        // Windows finds a file's descriptor through $SII, so it has to agree.
        let by_id = view_index::listed_data_io(io, SECURE_RECORD, stream::SII, &place.id.to_le_bytes())?;
        if by_id.is_some_and(|d| d.get(..20) == Some(&place.bytes()[..]))
            && descriptor_at_io(io, &place)?.as_deref() == Some(sd)
        {
            return Ok(Some(place.id));
        }
    }
    Ok(None)
}

/// Add `sd` to `$Secure` and return its new id.
///
/// `$SDS` first, then `$SII`, then `$SDH`, and the file that uses the id
/// after all of them: a cut-off leaves a descriptor nothing refers to, never
/// a file whose id names nothing.
fn insert_io<T: BlockIo + ?Sized>(io: &mut T, sd: &[u8]) -> Result<u32, Error> {
    // The indexes and $SDS have to be in the base record to be added to.
    let (_, record) = crate::mft_io::read_mft_record_io(io, SECURE_RECORD)?;
    if attr_io::find_attribute(&record, AttrType::AttributeList, None).is_some() {
        return Err(Error::refused("$Secure is spread over an $ATTRIBUTE_LIST"));
    }
    let size = SDS_HEADER_LEN + u32::try_from(sd.len()).map_err(|_| Error::invalid("a descriptor too long"))?;
    let hash = sdh_hash(sd);
    let keys = view_index::keys_io(io, SECURE_RECORD, stream::SII)?;
    let mut id = FIRST_ID;
    for (key, _) in &keys {
        let key: [u8; 4] = key[..].try_into().map_err(|_| Error::io("a $SII key that is not 4 bytes"))?;
        let next = u32::from_le_bytes(key).checked_add(1);
        id = id.max(next.ok_or_else(|| Error::refused("$Secure has no free security id"))?);
    }
    // Before the slower search for a place: neither index depends on it.
    let trial = Place { hash, id, offset: 0, size };
    view_index::check_put_io(io, SECURE_RECORD, stream::SII, &id.to_le_bytes(), &trial.bytes()).map_err(no_room)?;
    view_index::check_put_io(io, SECURE_RECORD, stream::SDH, &trial.sdh_key(), &trial.bytes()).map_err(no_room)?;

    let mut end = 0u64;
    for (key, _) in &keys {
        if let Some(data) = view_index::data_io(io, SECURE_RECORD, stream::SII, key)? {
            let place = Place::parse(&data)?;
            if place.hash == hash && place.size == size && descriptor_at_io(io, &place)?.as_deref() == Some(sd) {
                // A cut-off came between the two indexes: finish it.
                view_index::put_io(io, SECURE_RECORD, stream::SDH, &place.sdh_key(), &data).map_err(no_room)?;
                return Ok(place.id);
            }
            end = end.max(place.offset.saturating_add(u64::from(place.size)));
        }
    }
    let (id, offset) = free_place_io(io, id, end, sd)?;
    let place = Place { hash, id, offset, size };
    let data = place.bytes();
    let (sii_key, sdh_key) = (id.to_le_bytes(), place.sdh_key());

    let mut entry = data.to_vec();
    entry.extend_from_slice(sd);
    crate::write::put_in_sds_io(io, SECURE_RECORD, offset, &entry).map_err(no_room)?;
    view_index::put_io(io, SECURE_RECORD, stream::SII, &sii_key, &data).map_err(no_room)?;
    if let Err(e) = view_index::put_io(io, SECURE_RECORD, stream::SDH, &sdh_key, &data) {
        // Its room can have gone to the first index. Neither names it then,
        // and the next try uses the same place in $SDS again.
        // After a write that may have arrived, $SII has to keep it: an entry
        // in $SDH alone could give Windows an id that names nothing.
        if !e.wrote() {
            view_index::remove_io(io, SECURE_RECORD, stream::SII, &sii_key)?;
        }
        return Err(no_room(e));
    }
    Ok(id)
}

/// No room is a refusal here, so that the caller can create without a new
/// descriptor: none on the volume, or none in `$Secure`'s record, whose
/// indexes and run list cannot move out of it here (after some 1900 different
/// descriptors on a volume this crate formatted).
fn no_room(e: Error) -> Error {
    if e.kind() == Kind::NoSpace || e.contains("exceeds record capacity") || e.contains("exceed attr capacity") {
        return Error::refused(format!("no room in $Secure for another descriptor: {e}"));
    }
    e
}

/// The next free place in `$SDS` for an entry of `size` bytes, from `end`
/// on, and the id to use. An entry that a cut-off left there is used when it
/// is this same descriptor, and else stepped over with its id. Entries stay inside a 256 KiB region, and
/// every other region is the mirror of the one before.
fn free_place_io<T: BlockIo + ?Sized>(io: &mut T, mut id: u32, end: u64, sd: &[u8]) -> Result<(u32, u64), Error> {
    let size = u64::from(SDS_HEADER_LEN) + sd.len() as u64;
    let mut at = end.next_multiple_of(16);
    for _ in 0..1024 {
        let region = at / SDS_MIRROR_GAP;
        if region % 2 == 1 || at + size > (region + 1) * SDS_MIRROR_GAP {
            at = (region + 2 - region % 2) * SDS_MIRROR_GAP;
        }
        let there = crate::read::read_attribute_range(
            io, SECURE_RECORD, AttrType::Data, Some(stream::SDS), at, size as usize,
        )?;
        if there.iter().all(|&b| b == 0) {
            return Ok((id, at));
        }
        let left = there.get(..20).map(Place::parse).transpose()?;
        if left.as_ref().is_some_and(|p| p.offset == at && p.id >= id && p.id < u32::MAX && u64::from(p.size) == size && there[20..] == *sd) {
            return Ok((left.map_or(id, |p| p.id), at));
        }
        match left.filter(|p| p.offset == at && p.id >= id && p.size > SDS_HEADER_LEN) {
            Some(p) if p.size as usize <= LONGEST_DESCRIPTOR && p.id < u32::MAX => {
                id = p.id + 1;
                at = (at + u64::from(p.size)).next_multiple_of(16);
            }
            _ => break,
        }
    }
    Err(Error::new(Kind::Refused, "$Secure:$SDS holds something unexpected after its last descriptor"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVERYONE: &[u8] = &[1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0];
    const USERS: &[u8] = &[1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 0x21, 2, 0, 0];
    const AUTHENTICATED: &[u8] = &[1, 1, 0, 0, 0, 0, 0, 5, 11, 0, 0, 0];

    fn aces(sd: &[u8]) -> Vec<(u8, u8, u32, Vec<u8>)> {
        let sd = SecurityDescriptor::parse(sd).expect("parses");
        assert_eq!(sd.owner.unwrap().as_bytes(), ADMINISTRATORS);
        sd.dacl()
            .unwrap()
            .aces()
            .map(|a| {
                let f = a.fields().unwrap().unwrap();
                (a.ace_type, a.flags, f.mask, f.sid.as_bytes().to_vec())
            })
            .collect()
    }

    fn folder(entries: &[(u8, u8, u32, &[u8])]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for (kind, flags, mask, sid) in entries {
            push_ace(&mut bytes, *kind, *flags, *mask, sid);
        }
        descriptor(0x8004, &bytes, entries.len() as u16).unwrap()
    }

    /// What icacls shows for a file and a folder made in the root of a drive
    /// Windows 11 formatted: (I)(F), (I)(F), (I)(M), (I)(RX), and for the
    /// folder the inherit-only originals too.
    #[test]
    fn a_child_of_a_windows_root_gets_what_windows_gives_it() {
        let file = aces(&inherit(ROOT_SD, false));
        let effective = [
            (0, INHERITED, FULL_CONTROL, ADMINISTRATORS.to_vec()),
            (0, INHERITED, FULL_CONTROL, SYSTEM.to_vec()),
            (0, INHERITED, 0x0013_01BF, AUTHENTICATED.to_vec()),
            (0, INHERITED, 0x0012_00A9, USERS.to_vec()),
        ];
        assert_eq!(file, effective);
        let dir = aces(&inherit(ROOT_SD, true));
        assert_eq!(dir.iter().filter(|a| a.1 == INHERITED).cloned().collect::<Vec<_>>(), effective);
        assert_eq!(dir.iter().filter(|a| a.1 == 0x1B).map(|a| a.2).collect::<Vec<_>>(), [
            0x1000_0000, 0x1000_0000, 0xE001_0000, 0xA000_0000
        ]);
        // And a level further down it stays the same.
        assert_eq!(aces(&inherit(&inherit(ROOT_SD, true), false)), effective);
        assert_eq!(inherit(&inherit(ROOT_SD, true), true), inherit(ROOT_SD, true));
    }

    #[test]
    fn the_inherit_flags_are_followed() {
        let (oi, ci, np, io) = (OBJECT_INHERIT, CONTAINER_INHERIT, NO_PROPAGATE, INHERIT_ONLY);
        for (flags, file, dir) in [
            (0, None, None),
            (oi | ci, Some(INHERITED), Some(INHERITED | oi | ci)),
            (oi, Some(INHERITED), Some(INHERITED | oi | io)),
            (ci, None, Some(INHERITED | ci)),
            (oi | ci | np, Some(INHERITED), Some(INHERITED)),
            (oi | np, Some(INHERITED), None),
            (oi | ci | io, Some(INHERITED), Some(INHERITED | oi | ci)),
        ] {
            let parent = folder(&[(1, flags, 0x0012_0089, EVERYONE)]);
            for (is_dir, want) in [(false, file), (true, dir)] {
                match want {
                    Some(f) => assert_eq!(
                        aces(&inherit(&parent, is_dir)),
                        [(1, f, 0x0012_0089, EVERYONE.to_vec())],
                        "flags {flags:#x}, folder {is_dir}"
                    ),
                    None => assert_eq!(inherit(&parent, is_dir), private_descriptor()),
                }
            }
        }
    }

    #[test]
    fn creator_owner_becomes_the_owner() {
        let parent = folder(&[(0, OBJECT_INHERIT | CONTAINER_INHERIT | INHERIT_ONLY, 0x1000_0000, CREATOR_OWNER)]);
        assert_eq!(aces(&inherit(&parent, false)), [(0, INHERITED, FULL_CONTROL, ADMINISTRATORS.to_vec())]);
        assert_eq!(aces(&inherit(&parent, true)), [
            (0, INHERITED, FULL_CONTROL, ADMINISTRATORS.to_vec()),
            (0, 0x1B, 0x1000_0000, CREATOR_OWNER.to_vec()),
        ]);
    }

    /// Never more open than Windows: a private folder's children stay
    /// private, and entries that cannot be followed give nobody else access.
    #[test]
    fn what_cannot_be_followed_is_private() {
        let not_inheritable = folder(&[(0, 0, FULL_CONTROL, EVERYONE)]);
        let callback = folder(&[(0, 3, FULL_CONTROL, EVERYONE), (9, 3, FULL_CONTROL, EVERYONE)]);
        let mut null_dacl = not_inheritable.clone();
        null_dacl[16..20].fill(0);
        for parent in [&not_inheritable[..], &callback, &null_dacl, &[], &not_inheritable[..30]] {
            assert_eq!(inherit(parent, false), private_descriptor());
            assert_eq!(inherit(parent, true), private_descriptor());
        }
    }
}

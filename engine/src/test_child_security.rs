//! What a created file's descriptor is on a volume, and that `$Secure`
//! holds together as descriptors are added. [MacOS-NTFS-Writer patch 27]

use crate::attr_io::AttrType;
use crate::mkfs::{stream, ROOT_SD};
use crate::sds::{catalog, file_descriptor_io, mirror_state, MirrorState, SdsCopy, SDS_MIRROR_GAP};
use crate::secure::inherit;
use crate::write::{create_file_io, mkdir_io, read_security_id_io};
use crate::{test_image::ScratchVolume, view_index};

fn volume() -> ScratchVolume {
    const SIZE: u64 = 64 << 20;
    let mut dev = ScratchVolume::new("child_security", SIZE);
    crate::mkfs::format_filesystem(&mut dev, SIZE, 4096, 1024, None, Some(1)).unwrap();
    dev
}

/// Every descriptor in `$SDS` verifies in both copies and is in both indexes,
/// and the indexes hold nothing else.
fn check_secure(dev: &mut ScratchVolume) -> usize {
    let sds = crate::read::read_attribute_value(dev, 9, AttrType::Data, Some(stream::SDS)).unwrap();
    let mut n = 0;
    for e in catalog(&sds) {
        let e = e.unwrap();
        assert!(e.hash_verified() && e.offset_verified());
        if e.copy == SdsCopy::Mirror {
            continue;
        }
        n += 1;
        assert_eq!(mirror_state(&sds, &e), MirrorState::Same);
        let head = &sds[e.physical as usize..e.physical as usize + 20];
        let id = e.security_id.to_le_bytes();
        let sdh = [e.stored_hash.to_le_bytes(), id].concat();
        for (index, key) in [(stream::SII, &id[..]), (stream::SDH, &sdh[..])] {
            assert_eq!(view_index::data_io(dev, 9, index, key).unwrap().as_deref(), Some(head), "{index}");
        }
    }
    for index in [stream::SII, stream::SDH] {
        assert_eq!(view_index::keys_io(dev, 9, index).unwrap().len(), n, "{index}");
    }
    n
}

#[test]
fn what_is_created_on_a_formatted_volume_opens_for_everyone_windows_would_let_in() {
    let mut dev = volume();
    assert_eq!(file_descriptor_io(&mut dev, "/").unwrap(), ROOT_SD);
    assert_eq!(check_secure(&mut dev), 2);
    mkdir_io(&mut dev, "/", "d").unwrap();
    for (parent, name) in [("/", "a"), ("/", "b"), ("/d", "c"), ("/d", &"n".repeat(255))] {
        create_file_io(&mut dev, parent, name).unwrap();
        let path = format!("{}/{name}", parent.trim_end_matches('/'));
        assert_eq!(file_descriptor_io(&mut dev, &path).unwrap(), inherit(ROOT_SD, false), "{path}");
    }
    mkdir_io(&mut dev, "/d", "e").unwrap();
    assert_eq!(file_descriptor_io(&mut dev, "/d/e").unwrap(), inherit(ROOT_SD, true));
    // One for files and one for folders, each stored once.
    assert_eq!(check_secure(&mut dev), 4);
    assert_eq!(read_security_id_io(&mut dev, "/a").unwrap(), read_security_id_io(&mut dev, "/d/c").unwrap());
}

/// Enough descriptors to spill both indexes out of the record and to run
/// `$SDS` into its second pair of regions.
#[test]
fn secure_grows_past_its_record_and_its_first_region() {
    let mut dev = volume();
    let mut ids = std::collections::BTreeSet::new();
    let filler = [0u8; 2000];
    for i in 0..240u32 {
        // Only the length and the hash matter to the store.
        let sd = [&i.to_le_bytes()[..], &filler[..1200 + (i as usize % 7) * 4]].concat();
        let id = crate::secure::store_io(&mut dev, &sd).unwrap();
        assert!(ids.insert(id), "id {id:#x} handed out twice");
        assert_eq!(crate::secure::store_io(&mut dev, &sd).unwrap(), id, "stored once");
    }
    assert_eq!(check_secure(&mut dev), 2 + ids.len());
    let last = ids.last().unwrap().to_le_bytes();
    let place = view_index::data_io(&mut dev, 9, stream::SII, &last).unwrap().unwrap();
    assert!(u64::from_le_bytes(place[8..16].try_into().unwrap()) >= 2 * SDS_MIRROR_GAP);
    create_file_io(&mut dev, "/", "after").unwrap();
    assert_eq!(file_descriptor_io(&mut dev, "/after").unwrap(), inherit(ROOT_SD, false));
}

/// With no room left in its record, `$Secure` takes no descriptor and stays
/// as it is, and creating still works.
#[test]
fn a_full_secure_record_does_not_stop_a_create() {
    let mut dev = volume();
    crate::mft_io::update_mft_record_io(&mut dev, 9, |record| {
        let used = u32::from_le_bytes(record[0x18..0x1C].try_into().unwrap()) as usize;
        let mut pad = vec![0u8; record.len() - used - 8];
        pad.truncate(pad.len() / 8 * 8);
        let len = pad.len() as u32;
        pad[..4].copy_from_slice(&0xE0u32.to_le_bytes());
        pad[4..8].copy_from_slice(&len.to_le_bytes());
        pad[14..16].copy_from_slice(&99u16.to_le_bytes());
        pad[16..20].copy_from_slice(&(len - 24).to_le_bytes());
        pad[20..22].copy_from_slice(&24u16.to_le_bytes());
        crate::attr_resize::insert_attribute_sorted(record, &pad)
    })
    .unwrap();
    let refusal = crate::secure::store_io(&mut dev, &inherit(ROOT_SD, false)).unwrap_err();
    assert_eq!(refusal.kind(), crate::error::Kind::Refused, "{refusal}");
    assert_eq!(check_secure(&mut dev), 2);
    create_file_io(&mut dev, "/", "a").unwrap();
    assert_eq!(file_descriptor_io(&mut dev, "/a").unwrap(), ROOT_SD);
}

/// A cut-off after `$SDS` and before the indexes leaves a descriptor nothing
/// refers to. The next one goes after it and takes another id, and the same
/// one uses it.
#[test]
fn a_descriptor_a_cut_off_left_is_used_or_stepped_over() {
    let mut dev = volume();
    create_file_io(&mut dev, "/", "a").unwrap();
    let id = read_security_id_io(&mut dev, "/a").unwrap().unwrap();
    let data = view_index::data_io(&mut dev, 9, stream::SII, &id.to_le_bytes()).unwrap().unwrap();
    let forget = |dev: &mut ScratchVolume| {
        assert!(view_index::remove_io(dev, 9, stream::SII, &id.to_le_bytes()).unwrap());
        assert!(view_index::remove_io(dev, 9, stream::SDH, &data[..8]).unwrap());
    };
    forget(&mut dev);
    create_file_io(&mut dev, "/", "b").unwrap();
    assert_eq!(read_security_id_io(&mut dev, "/b").unwrap(), Some(id));
    assert_eq!(check_secure(&mut dev), 3);

    forget(&mut dev);
    mkdir_io(&mut dev, "/", "d").unwrap();
    assert!(read_security_id_io(&mut dev, "/d").unwrap().unwrap() > id);
    assert_eq!(file_descriptor_io(&mut dev, "/d").unwrap(), inherit(ROOT_SD, true));
}

/// Room in the record for an entry in one index and not in both: every try
/// is refused, and they leave one unused descriptor and not one each.
#[test]
fn room_for_one_index_only_does_not_fill_sds() {
    for left in [40usize, 48, 56, 64, 72] {
        let mut dev = volume();
        crate::mft_io::update_mft_record_io(&mut dev, 9, |record| {
            let used = u32::from_le_bytes(record[0x18..0x1C].try_into().unwrap()) as usize;
            let mut pad = vec![0u8; (record.len() - used - left) / 8 * 8];
            let len = pad.len() as u32;
            pad[..4].copy_from_slice(&0xE0u32.to_le_bytes());
            pad[4..8].copy_from_slice(&len.to_le_bytes());
            pad[14..16].copy_from_slice(&99u16.to_le_bytes());
            pad[16..20].copy_from_slice(&(len - 24).to_le_bytes());
            pad[20..22].copy_from_slice(&24u16.to_le_bytes());
            crate::attr_resize::insert_attribute_sorted(record, &pad)
        })
        .unwrap();
        for i in 0..5 {
            create_file_io(&mut dev, "/", &format!("f{i}")).unwrap();
        }
        let sds = crate::read::read_attribute_value(&mut dev, 9, AttrType::Data, Some(stream::SDS)).unwrap();
        let primaries = catalog(&sds).filter(|e| e.as_ref().is_ok_and(|e| e.copy == SdsCopy::Primary)).count();
        assert!(primaries <= 3, "{left} bytes left: {primaries} descriptors");
        assert_eq!(view_index::keys_io(&mut dev, 9, stream::SII).unwrap().len(), view_index::keys_io(&mut dev, 9, stream::SDH).unwrap().len());
    }
}

/// A cut-off after `$SII` and before `$SDH`: the next use of the descriptor
/// completes it instead of adding a second one.
#[test]
fn a_cut_off_between_the_indexes_is_finished() {
    let mut dev = volume();
    create_file_io(&mut dev, "/", "a").unwrap();
    let id = read_security_id_io(&mut dev, "/a").unwrap().unwrap();
    let data = view_index::data_io(&mut dev, 9, stream::SII, &id.to_le_bytes()).unwrap().unwrap();
    assert!(view_index::remove_io(&mut dev, 9, stream::SDH, &data[..8]).unwrap());
    create_file_io(&mut dev, "/", "b").unwrap();
    assert_eq!(read_security_id_io(&mut dev, "/b").unwrap(), Some(id));
    assert_eq!(check_secure(&mut dev), 3);
}

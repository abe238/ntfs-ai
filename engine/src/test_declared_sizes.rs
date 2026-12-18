//! A size stated on the drive is compared with what its reader needs, or with
//! the device, before anything of that size is held. [MacOS-NTFS-Writer patch 21]

use crate::attr_io::{self, attr_off, AttrType};
use crate::block_io::BlockIo;
use crate::error::Error;
use crate::mft_io::{read_boot_params_io, read_mft_record_io, update_mft_record_io};
use crate::mkfs::format_filesystem;
use crate::read::{read_value_from_record, Holes};
use crate::test_image::ScratchVolume;

const SIZE: u64 = 16 << 20;
const UPCASE: u64 = 10;

fn volume() -> ScratchVolume {
    let mut dev = ScratchVolume::new("declared-sizes", SIZE);
    format_filesystem(&mut dev, SIZE, 4096, 1024, None, Some(7)).expect("format");
    dev
}

/// Counts the bytes read.
struct Counted(ScratchVolume, u64);

impl BlockIo for Counted {
    fn read_exact_at(&mut self, at: u64, buf: &mut [u8]) -> Result<(), String> {
        self.1 += buf.len() as u64;
        self.0.read_exact_at(at, buf)
    }
    fn write_all_at(&mut self, at: u64, buf: &[u8]) -> Result<(), String> {
        self.0.write_all_at(at, buf)
    }
    fn size(&self) -> u64 {
        self.0.size()
    }
}

/// `$UpCase` as long as the volume, and mapped to all of it: the table is
/// loaded, and nothing past it.
#[test]
fn a_huge_upcase_is_read_as_far_as_the_table() {
    let mut dev = volume();
    update_mft_record_io(&mut dev, UPCASE, |record| {
        let data = attr_io::find_attribute(record, AttrType::Data, None).unwrap();
        let mpo = usize::from(data.non_resident_mapping_pairs_offset.unwrap());
        let runs = crate::data_runs::decode_runs(
            &record[data.attr_offset + mpo..data.attr_offset + data.attr_length],
        )?;
        let lcn = runs[0].lcn.unwrap();
        let clusters = SIZE / 4096 - lcn - 1;
        let runs = [crate::data_runs::DataRun {
            starting_vcn: 0,
            length: clusters,
            lcn: Some(lcn),
        }];
        let mut attr = record[data.attr_offset..data.attr_offset + mpo].to_vec();
        attr.extend(crate::data_runs::encode_runs(&runs)?);
        attr.resize(crate::record_build::align8(attr.len()), 0);
        let len = attr.len() as u32;
        attr[4..8].copy_from_slice(&len.to_le_bytes());
        attr[0x18..0x20].copy_from_slice(&(clusters - 1).to_le_bytes());
        for at in [0x28, 0x30, 0x38] {
            attr[at..at + 8].copy_from_slice(&(clusters * 4096).to_le_bytes());
        }
        crate::attr_resize::replace_attribute(record, data.attr_offset, &attr)
    })
    .unwrap();
    let mut dev = Counted(dev, 0);
    let table = crate::upcase::UpcaseTable::load_io(&mut dev).expect("load");
    assert_eq!(table.upcase(b'a'.into()), u16::from(b'A'));
    assert!(dev.1 < 256 << 10, "{} bytes read for a 128 KiB table", dev.1);
}

/// The kinds of attribute that have a ceiling of their own.
#[test]
fn a_value_longer_than_its_kind_can_be_is_refused() {
    let mut dev = volume();
    let (params, mut record) = read_mft_record_io(&mut dev, UPCASE).unwrap();
    let data = attr_io::find_attribute(&record, AttrType::Data, None).unwrap();
    let mut read = |kind: AttrType, len: u64| -> Result<Vec<u8>, Error> {
        let mut loc = data;
        loc.type_code = kind as u32;
        loc.non_resident_value_length = Some(len);
        let at = data.attr_offset + attr_off::NONRES_INITIALIZED_LENGTH;
        record[at..at + 8].copy_from_slice(&len.to_le_bytes());
        read_value_from_record(&mut dev, &params, &record, &loc, Holes::AreZeros)
    };
    for (kind, most) in [
        (AttrType::AttributeList, 256 << 10),
        (AttrType::ExtendedAttribute, 256 << 10),
        (AttrType::SecurityDescriptor, 256 << 10),
        (AttrType::ReparsePoint, 64 << 10),
        (AttrType::ObjectId, 64 << 10),
    ] {
        assert_eq!(read(kind, most).unwrap().len() as u64, most, "{kind:?}");
        assert!(read(kind, most + 1).is_err(), "{kind:?} of {} bytes", most + 1);
    }
    // A file's data has no ceiling but the volume.
    assert!(read(AttrType::Data, 4 << 20).is_ok());
    assert!(read(AttrType::Data, SIZE + 1).is_err());
}

/// Every geometry the boot sector can state that no NTFS volume has.
#[test]
fn an_impossible_geometry_is_refused() {
    let mut dev = volume();
    let mut good = [0u8; 512];
    dev.read_exact_at(0, &mut good).unwrap();
    let mut taken = Vec::new();
    let mut with = |what: &str, patch: &[(usize, &[u8])], refused: bool| {
        let mut boot = good;
        for (at, bytes) in patch {
            boot[*at..at + bytes.len()].copy_from_slice(bytes);
        }
        dev.write_all_at(0, &boot).unwrap();
        if read_boot_params_io(&mut dev).is_err() != refused {
            taken.push(what.to_string());
        }
    };
    for (bytes, refused) in [(0u16, true), (1, true), (128, true), (256, true), (512, false), (4096, false), (8192, true), (32768, true)] {
        with(&format!("{bytes}-byte sectors"), &[(0x0B, &bytes.to_le_bytes()), (0x0D, &[1]), (0x44, &[0xF4])], refused);
    }
    for (count, refused) in [(0u8, true), (3, true), (0x80, false), (0xF4, false), (0xF3, true)] {
        with(&format!("{count:#x} sectors per cluster"), &[(0x0D, &[count]), (0x44, &[0xF4])], refused);
    }
    // 4096 sectors of 4096 bytes: a 16 MiB cluster.
    with("a 16 MiB cluster", &[(0x0B, &4096u16.to_le_bytes()), (0x0D, &[0xF4]), (0x44, &[0xF4])], true);
    for (size, refused) in [(0u8, true), (1, false), (3, true), (4, false), (5, true), (127, true), (0xF6, false), (0x80, true), (0xE1, true)] {
        with(&format!("a record size of {size:#x}"), &[(0x40, &[size])], refused);
    }
    assert!(taken.is_empty(), "judged wrong: {taken:#?}");
}

/// A volume larger than what holds it is read, as Windows' own raw images
/// are, and no way of writing to it starts.
#[test]
fn a_volume_past_its_device_is_read_and_not_written() {
    let mut dev = volume();
    dev.write_all_at(0x28, &(SIZE / 512 + 8).to_le_bytes()).unwrap();
    crate::read::read_volume_info(&mut dev).expect("read");
    let mut before = vec![0; SIZE as usize];
    dev.read_exact_at(0, &mut before).unwrap();
    for refused in [
        crate::fsck::prepare_rw_mount_io(&mut dev).err(),
        crate::fsck::prepare_rw_mount_replaying_io(&mut dev).err(),
        crate::fsck::begin_write_session_io(&mut dev).err(),
        crate::fsck::replay_logfile_io(&mut dev).err(),
    ] {
        let refused = refused.expect("a write began").to_string();
        assert!(refused.contains("part of it is missing"), "{refused}");
    }
    let mut after = vec![0; SIZE as usize];
    dev.read_exact_at(0, &mut after).unwrap();
    assert!(before == after, "something was written");
}

/// The unnamed or named non-resident attribute `kind` of record `number`, given
/// `clusters` clusters from `lcn` on and `len` bytes.
fn restate(dev: &mut ScratchVolume, number: u64, kind: AttrType, name: Option<&str>, lcn: u64, clusters: u64, len: u64) {
    update_mft_record_io(dev, number, |record| {
        let held = attr_io::find_attribute(record, kind, name).unwrap();
        let mpo = usize::from(held.non_resident_mapping_pairs_offset.unwrap());
        let runs = [crate::data_runs::DataRun { starting_vcn: 0, length: clusters, lcn: Some(lcn) }];
        let mut attr = record[held.attr_offset..held.attr_offset + mpo].to_vec();
        attr.extend(crate::data_runs::encode_runs(&runs)?);
        attr.resize(crate::record_build::align8(attr.len()), 0);
        let total = attr.len() as u32;
        attr[4..8].copy_from_slice(&total.to_le_bytes());
        attr[0x18..0x20].copy_from_slice(&(clusters - 1).to_le_bytes());
        for (at, value) in [(0x28, clusters * 4096), (0x30, len), (0x38, len)] {
            attr[at..at + 8].copy_from_slice(&value.to_le_bytes());
        }
        crate::attr_resize::replace_attribute(record, held.attr_offset, &attr)
    })
    .unwrap();
}

/// On a volume with room for them: sizes the device allows and no reader needs.
#[test]
fn sizes_a_large_volume_has_room_for_are_bounded_too() {
    const LARGE: u64 = 16 << 30; // sparse: some MiB on the disk
    let mut base = ScratchVolume::new("declared-large", LARGE);
    format_filesystem(&mut base, LARGE, 4096, 1024, None, Some(7)).expect("format");
    let free = 1 << 20;

    let mut dev = base.clone();
    restate(&mut dev, 9, AttrType::Data, Some("$SDS"), free, (2 << 30) / 4096, 2 << 30);
    crate::write::create_file_io(&mut dev, "/", "f").unwrap();
    crate::write::set_security_id_io(&mut dev, "/f", 0x100).unwrap();
    let e = crate::sds::file_descriptor_io(&mut dev, "/f").unwrap_err().to_string();
    assert!(e.contains("too many to read"), "{e}");

    let mut dev = base.clone();
    restate(&mut dev, 2, AttrType::Data, None, (9 << 30) / 4096, (5 << 30) / 4096, 5 << 30);
    let e = crate::fsck::replay_logfile_io(&mut dev).unwrap_err().to_string();
    assert!(e.contains("past 4 GiB"), "{e}");

    // A bitmap of two million ones, over an $MFT of a few records.
    let mut dev = base.clone();
    dev.write_all_at(free * 4096, &vec![0xFF; 64 * 4096]).unwrap();
    restate(&mut dev, 0, AttrType::Bitmap, None, free, 64, 64 * 4096);
    let found = crate::fsck::check_io(&mut dev).unwrap().findings.len();
    assert!((100_000..101_000).contains(&found), "{found} findings");

    // An $MFT and a bitmap of 2^50 records and bits.
    let mut dev = base;
    let mft = read_boot_params_io(&mut dev).unwrap().mft_lcn;
    restate(&mut dev, 0, AttrType::Data, None, mft, 1 << 48, 1 << 60);
    restate(&mut dev, 0, AttrType::Bitmap, None, free, 1 << 40, 1 << 47);
    let e = crate::read::mft_proves_not_in_root(&mut dev, "hiberfil.sys").unwrap_err().to_string();
    assert!(e.contains("more than the device has room for"), "{e}");
}

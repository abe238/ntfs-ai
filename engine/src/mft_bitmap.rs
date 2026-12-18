//! Track MFT record allocation via `$MFT`'s unnamed `$Bitmap` attribute.
//!
//! Separate from the volume-level `$Bitmap` (MFT record 6, tracks clusters).
//! `$MFT`'s own `$Bitmap` (a `$Bitmap` attribute on record 0) has one bit
//! per MFT record: 1 ⇒ record in use, 0 ⇒ free.
//!
//! On small volumes this bitmap is typically resident. On larger volumes
//! it's non-resident and stored in clusters via its own data-run list.
//!
//! Both layouts are handled here, and **both read and write the same
//! storage**. The resident form is read back out of `$MFT`'s own record,
//! not from a copy taken at [`locate_io`] time: a copy goes stale the
//! instant a bit is written, and the callers of this module allocate a
//! record and then, on a later failure, free the bit they have just set.
//! A read that could not see the preceding write turned every one of
//! those rollbacks into a no-op and leaked the MFT record.
//!
//! Reference: Microsoft's [Master File Table notes] distinguish `$Mft`'s
//! record-use bitmap from `$Bitmap`'s cluster-use bitmap.
//!
//! [Master File Table notes]: https://learn.microsoft.com/en-us/windows/win32/devnotes/master-file-table

use crate::attr_io::{self, AttrType};
use crate::block_io::{BlockIo, PathIo};
use crate::data_runs::{self, DataRun};
use crate::error::Error;
use crate::mft_io::{read_mft_record_io, update_mft_record_io, BootParams};

use std::path::Path;

/// `$MFT` is always MFT record 0.
const MFT_RECORD_NUMBER: u64 = 0;

pub struct MftBitmap {
    pub params: BootParams,
    pub layout: MftBitmapLayout,
    /// How many records `$MFT` itself holds: its unnamed `$DATA`'s
    /// initialized size over the record size. Records past this have no
    /// storage, whatever the bitmap says about them.
    ///
    /// Windows sizes `$MFT:$Bitmap` well ahead of `$MFT` -- 32,832 bits
    /// for 1,280 records on a 127 MiB volume it formatted -- and grows
    /// `$MFT` by extending `$DATA` alone, leaving the bitmap's length as
    /// it was. A clear bit past this count is not a free record (#415).
    pub records: u64,
}

pub enum MftBitmapLayout {
    Resident {
        /// Byte offset within `$MFT`'s own record where the resident data
        /// starts. Every read and every write goes through here — the
        /// bitmap's bytes are deliberately *not* cached in this struct.
        data_offset_in_record: usize,
        /// Length of the resident value, in bytes.
        value_length: usize,
        /// Record-number ceiling (bitmap length in bits).
        total_bits: u64,
    },
    NonResident {
        runs: Vec<DataRun>,
        total_bits: u64,
    },
}

impl MftBitmap {
    /// Record-number ceiling: how many bits this bitmap describes.
    ///
    /// Bounded by how many MFT records the volume could hold. The
    /// declared bit count is `$MFT:$Bitmap`'s `data_length` times
    /// eight, off the disk, with nothing tying it to `$MFT` -- and
    /// `count_free_io` loops over every byte of it, one read per byte.
    /// At the field's maximum that is 2^61 iterations.
    ///
    /// A bit describes a record, and a record occupies
    /// `file_record_size` bytes of a volume that has only so many.
    pub fn total_bits(&self) -> u64 {
        let declared = match &self.layout {
            MftBitmapLayout::Resident { total_bits, .. } => *total_bits,
            MftBitmapLayout::NonResident { total_bits, .. } => *total_bits,
        };
        let record_size = self.params.file_record_size.max(1);
        let capacity = self.params.volume_bytes() / record_size;
        // A volume that does not say how big it is cannot judge the
        // bitmap, and answering zero to every question would be worse
        // than answering what the bitmap said.
        if capacity == 0 {
            return declared;
        }
        declared.min(capacity)
    }

    /// The records an allocation may hand out: those the bitmap describes
    /// AND `$MFT` holds. Everything that searches or counts free records
    /// stops here, so what is reported free is what can be allocated.
    pub fn record_limit(&self) -> u64 {
        self.total_bits().min(self.records)
    }

    /// Every record `$MFT` holds, whatever its bitmap describes.
    pub(crate) fn mft_records(&self) -> u64 {
        self.records
    }

    /// The bit count `$MFT:$Bitmap` declares, unbounded by the volume.
    fn declared_bits(&self) -> u64 {
        match &self.layout {
            MftBitmapLayout::Resident { total_bits, .. } => *total_bits,
            MftBitmapLayout::NonResident { total_bits, .. } => *total_bits,
        }
    }
}

/// `$MFT`'s unnamed `$DATA` as record zero holds it: its run list and its
/// initialized size in bytes.
fn mft_data(record: &[u8]) -> Result<(Vec<DataRun>, u64), Error> {
    let data = attr_io::find_attribute(record, AttrType::Data, None)
        .ok_or(Error::io("$MFT has no unnamed $DATA"))?;
    if data.is_resident {
        return Err(Error::io("$MFT's unnamed $DATA is resident"));
    }
    let mpo = data
        .non_resident_mapping_pairs_offset
        .ok_or(Error::io("$MFT:$DATA has no mapping-pairs offset"))? as usize;
    let end = data.attr_offset + data.attr_length;
    if data.attr_offset + 0x40 > end || data.attr_offset + mpo > end || end > record.len() {
        return Err(Error::io("$MFT:$DATA header is truncated"));
    }
    let runs = data_runs::decode_runs(&record[data.attr_offset + mpo..end])?;
    let size = |off: usize| {
        u64::from_le_bytes(
            record[data.attr_offset + off..data.attr_offset + off + 8]
                .try_into()
                .expect("eight bytes"),
        )
    };
    // A record past the initialized size reads as zeros, not as a record.
    Ok((runs, size(0x30).min(size(0x38))))
}

pub fn locate(image: &Path) -> Result<MftBitmap, Error> {
    let mut io = PathIo::open_ro(image)?;
    locate_io(&mut io)
}

pub fn locate_io<T: BlockIo + ?Sized>(io: &mut T) -> Result<MftBitmap, Error> {
    let (params, record) = read_mft_record_io(io, MFT_RECORD_NUMBER)?;
    let (_, mft_bytes) = mft_data(&record)?;
    let records = mft_bytes / params.file_record_size.max(1);

    // $MFT's unnamed $Bitmap (attribute type 0xB0, name "").
    let bm = attr_io::find_attribute(&record, AttrType::Bitmap, None)
        .ok_or_else(|| Error::io("$MFT has no unnamed $Bitmap"))?;

    let layout = if bm.is_resident {
        let val_off = bm
            .resident_value_offset
            .ok_or(Error::io("no value_offset"))? as usize;
        let val_len = bm
            .resident_value_length
            .ok_or(Error::io("no value_length"))? as usize;
        let data_offset_in_record = bm.attr_offset + val_off;
        if data_offset_in_record + val_len > record.len() {
            return Err(Error::io(format!(
                "resident $MFT:$Bitmap [{data_offset_in_record}..\
                 {}] extends past record end {}",
                data_offset_in_record + val_len,
                record.len()
            )));
        }
        MftBitmapLayout::Resident {
            data_offset_in_record,
            value_length: val_len,
            total_bits: val_len as u64 * 8,
        }
    } else {
        let mpo = bm
            .non_resident_mapping_pairs_offset
            .ok_or(Error::io("no mapping_pairs_offset"))? as usize;
        let runs =
            data_runs::decode_runs(&record[bm.attr_offset + mpo..bm.attr_offset + bm.attr_length])?;
        let data_length = bm
            .non_resident_value_length
            .ok_or(Error::io("no value_length"))?;
        // The declared length is an on-disk field, and it was multiplied
        // by eight raw: at 2^61 or more that panicked in a debug build and
        // wrapped in release, to a small bit count under which records in
        // use read as free and `find_free_record` handed one out (#476).
        // A value cannot be longer than the clusters its runs hold, so it
        // is bounded by those first, as the volume bitmap is.
        let run_bytes = runs
            .iter()
            .try_fold(0u64, |sum, r| sum.checked_add(r.length))
            .and_then(|clusters| clusters.checked_mul(params.cluster_size))
            .ok_or_else(|| Error::io("$MFT:$Bitmap's runs hold more bytes than a u64 counts"))?;
        if data_length > run_bytes {
            return Err(Error::io(format!(
                "$MFT:$Bitmap says its value is {data_length} bytes, and its runs hold \
                 {run_bytes}"
            )));
        }
        MftBitmapLayout::NonResident {
            runs,
            total_bits: data_length.checked_mul(8).ok_or_else(|| {
                Error::io(format!(
                    "$MFT:$Bitmap's {data_length} bytes hold more bits than a u64 counts"
                ))
            })?,
        }
    };

    Ok(MftBitmap {
        params,
        layout,
        records,
    })
}

/// Is MFT record `n` marked in-use in `$MFT:$Bitmap`?
pub fn is_allocated(image: &Path, bm: &MftBitmap, n: u64) -> Result<bool, Error> {
    let mut io = PathIo::open_ro(image)?;
    is_allocated_io(&mut io, bm, n)
}

pub fn is_allocated_io<T: BlockIo + ?Sized>(
    io: &mut T,
    bm: &MftBitmap,
    n: u64,
) -> Result<bool, Error> {
    let byte_idx = n / 8;
    let bit = (n % 8) as u8;
    let byte = read_bitmap_byte_io(io, bm, byte_idx)?;
    Ok((byte >> bit) & 1 != 0)
}

/// The first record a file may be given. Records 0 to 15 are the
/// metafiles and 16 to 23 are reserved: Windows keeps them for `$MFT`'s
/// own extension records and gives a file a record from 24 up, as
/// ntfs-3g does.
pub const FIRST_USER_RECORD: u64 = 24;

/// Find the first free MFT record number at or after `hint`, wrapping
/// round to the start. Returns `None` when every record `$MFT` holds is
/// in use -- see [`MftBitmap::record_limit`]; growing `$MFT` is
/// [`find_or_grow_free_record_io`]'s job.
///
/// This is a search of the bitmap, and record numbers below
/// [`FIRST_USER_RECORD`] are bits like any other. A record for a file
/// comes from [`find_or_grow_free_record_io`], which never returns one.
pub fn find_free_record(image: &Path, bm: &MftBitmap, hint: u64) -> Result<Option<u64>, Error> {
    let mut io = PathIo::open_ro(image)?;
    find_free_record_io(&mut io, bm, hint)
}

pub fn find_free_record_io<T: BlockIo + ?Sized>(
    io: &mut T,
    bm: &MftBitmap,
    hint: u64,
) -> Result<Option<u64>, Error> {
    find_free_record_from_io(io, bm, hint, 0)
}

/// [`find_free_record_io`] over records from `floor` up: the wrap goes
/// round to `floor`, not to 0.
fn find_free_record_from_io<T: BlockIo + ?Sized>(
    io: &mut T,
    bm: &MftBitmap,
    hint: u64,
    floor: u64,
) -> Result<Option<u64>, Error> {
    let total = bm.record_limit();
    let hint = hint.max(floor);
    // Two passes: [hint..total), then [floor..hint).
    for (begin, finish) in [(hint, total), (floor, hint.min(total))] {
        let mut n = begin;
        while n < finish {
            let first = n / 8;
            for (i, byte) in read_bitmap_bytes_io(io, bm, first, finish.div_ceil(8))?.iter().enumerate() {
                let at = (first + i as u64) * 8;
                // The bits below `n` in its first byte are not asked for.
                let used = if at < n { byte | ((1u8 << (n - at)) - 1) } else { *byte };
                if used != 0xFF {
                    let found = at + u64::from(used.trailing_ones());
                    if found < finish {
                        return Ok(Some(found));
                    }
                }
                n = at + 8;
            }
        }
    }
    Ok(None)
}

/// Return a free record for a file, from [`FIRST_USER_RECORD`] up,
/// extending `$MFT` when its current record range is full.
///
/// The search used to wrap round to 0, so with every record from 24 up
/// in use, a volume whose bitmap leaves 16 to 23 clear -- as Windows'
/// does -- had them handed to user files.
pub fn find_or_grow_free_record_io<T: BlockIo + ?Sized>(
    io: &mut T,
    hint: u64,
) -> Result<(MftBitmap, u64), Error> {
    let current = locate_io(io)?;
    if let Some(record) = find_free_record_from_io(io, &current, hint, FIRST_USER_RECORD)? {
        return Ok((current, record));
    }
    // Windows moves the later runs of a `$MFT` in many pieces out of record zero. Growing from
    // the runs left there would cut off every record past them. [MacOS-NTFS-Writer patch 26]
    let (_, record0) = read_mft_record_io(io, MFT_RECORD_NUMBER)?;
    if attr_io::find_attribute(&record0, AttrType::AttributeList, None).is_some() {
        return Err(Error::refused(
            "the drive's file table is full and lies in too many pieces to be made longer here; \
             nothing was written. Delete files you don't need to make room for new ones",
        ));
    }
    let current = with_room_for_growth_io(io, current)?;
    grow_io(io, &current)?;
    let grown = locate_io(io)?;
    let record = find_free_record_from_io(io, &grown, current.record_limit(), FIRST_USER_RECORD)?
        .ok_or(Error::io("$MFT growth exposed no free records"))?;
    Ok((grown, record))
}

/// The fewest records `$MFT` grows by, and the most.
const RECORDS_PER_GROWTH: u64 = 64;
const MAX_RECORDS_PER_GROWTH: u64 = 1 << 14;

/// Append storage for records to `$MFT`, and extend `$MFT:$Bitmap` to
/// describe them when it does not already.
///
/// An eighth more records at a time, and 64 at least: the runs of `$MFT` are
/// all named in record zero, which has room for about a hundred. At 64 a time
/// a volume stopped taking files near 10,000, with most of it free.
/// [MacOS-NTFS-Writer patch 22]
///
/// Ceiling: a record zero that is full and an `$MFT` that cannot grow in
/// place still refuse. Moving its runs to extension records would lift that.
///
/// The bitmap is extended only when it is shorter than `$MFT` will be.
/// Windows allocates it well ahead of `$MFT`, and when Windows grew `$MFT`
/// on a volume it was writing it extended `$DATA` and left the bitmap's
/// length alone; this does the same.
fn grow_io<T: BlockIo + ?Sized>(io: &mut T, old: &MftBitmap) -> Result<(), Error> {
    let params = old.params;
    let least = (params.file_record_size * RECORDS_PER_GROWTH).div_ceil(params.cluster_size);
    let wanted = (old.records / 8).clamp(RECORDS_PER_GROWTH, MAX_RECORDS_PER_GROWTH);
    let mut clusters = (params.file_record_size * wanted).div_ceil(params.cluster_size);
    // `$MFT`'s end, from its run list: the new extent is appended there,
    // and every record from the old end to the new one becomes usable.
    let (_, record0) = read_mft_record_io(io, MFT_RECORD_NUMBER)?;
    let (mft_runs, _) = mft_data(&record0)?;
    let end_vcn = mft_runs
        .iter()
        .map(|r| r.starting_vcn + r.length)
        .max()
        .unwrap_or(0);
    let volume_bitmap = crate::bitmap::locate_bitmap_io(io)?;
    // Right after its last run if that is free, so the run only gets longer.
    let hint = after_last_run(&mft_runs, params.mft_lcn);
    let lcn = loop {
        if let Some(lcn) = crate::bitmap::find_free_run_io(io, &volume_bitmap, clusters, hint)? {
            break lcn;
        }
        if clusters <= least {
            return Err(Error::no_space(format!(
                "no contiguous free run of {clusters} clusters for $MFT growth"
            )));
        }
        clusters = (clusters / 2).max(least);
    };
    let new_records = end_vcn
        .checked_add(clusters)
        .and_then(|n| n.checked_mul(params.cluster_size))
        .ok_or(Error::io("grown $MFT length overflows"))?
        / params.file_record_size.max(1);
    crate::bitmap::allocate_io(io, &volume_bitmap, lcn, clusters)?;

    let result = (|| {
        let span = clusters
            .checked_mul(params.cluster_size)
            .ok_or(Error::io("$MFT growth span overflows"))?;
        let at = crate::mft_io::cluster_span(&params, lcn, 0, 0, span, io.size())?;
        zero_io(io, at, span)?;

        // Every record the growth makes usable starts free. Bytes past
        // the bitmap's declared length hold nothing yet and are written
        // whole; inside it only those records' bits are cleared, so a
        // bit Windows set for a record below them is left alone.
        let declared_bits = old.declared_bits();
        let declared_bytes = declared_bits.div_ceil(8);
        let first = old.records.min(declared_bits);
        let new_bitmap_bytes = new_records.div_ceil(8);
        // Windows keeps $MFT:$Bitmap's length a multiple of 8 bytes, and
        // chkdsk reports "the MFT BITMAP attribute is incorrect" for any
        // other length. [MacOS-NTFS-Writer patch 14]
        let declared_len = new_records.div_ceil(64) * 8;
        match &old.layout {
            MftBitmapLayout::NonResident { .. } => {
                let from = first / 8;
                let mut bits = Vec::new();
                for byte in from..declared_len.max(new_bitmap_bytes) {
                    if byte >= declared_bytes {
                        bits.push(0);
                        continue;
                    }
                    let lo = (byte * 8).max(first) - byte * 8;
                    let hi = (byte * 8 + 8).min(new_records).saturating_sub(byte * 8);
                    let mask = (lo..hi).fold(0u8, |m, bit| m | (1 << bit));
                    bits.push(read_bitmap_byte_io(io, old, byte)? & !mask);
                }
                write_bitmap_bytes_io(io, old, from, &bits)?;
            }
            MftBitmapLayout::Resident { .. } => {
                return Err(Error::io(
                    "growing a resident $MFT:$Bitmap is not supported",
                ))
            }
        }

        crate::mft_io::update_mft_record_io(io, MFT_RECORD_NUMBER, |record| {
            let data = attr_io::find_attribute(record, AttrType::Data, None)
                .ok_or(Error::io("$MFT has no unnamed $DATA"))?;
            if data.is_resident {
                return Err(Error::io("$MFT's unnamed $DATA is resident"));
            }
            let mpo = data
                .non_resident_mapping_pairs_offset
                .ok_or(Error::io("$MFT:$DATA has no mapping-pairs offset"))?
                as usize;
            let mapping_start = data.attr_offset + mpo;
            let mapping_end = data.attr_offset + data.attr_length;
            let mut runs = data_runs::decode_runs(&record[mapping_start..mapping_end])?;
            let next_vcn = runs
                .iter()
                .map(|r| r.starting_vcn + r.length)
                .max()
                .unwrap_or(0);
            if let Some(last) = runs
                .last_mut()
                .filter(|run| run.lcn.is_some_and(|old_lcn| old_lcn + run.length == lcn))
            {
                last.length += clusters;
            } else {
                runs.push(DataRun {
                    starting_vcn: next_vcn,
                    length: clusters,
                    lcn: Some(lcn),
                });
            }
            let encoded = data_runs::encode_runs(&runs)?;
            let new_bytes = next_vcn
                .checked_add(clusters)
                .and_then(|n| n.checked_mul(params.cluster_size))
                .ok_or(Error::io("grown $MFT length overflows"))?;
            // A new run often needs more mapping-pairs bytes than the
            // formatter reserved. Grow the attribute within record zero,
            // moving the following $Bitmap attribute with it.
            let new_attr_len = crate::record_build::align8(mpo + encoded.len());
            let mut new_data = vec![0u8; new_attr_len];
            new_data[..mpo].copy_from_slice(&record[data.attr_offset..mapping_start]);
            new_data[4..8].copy_from_slice(&(new_attr_len as u32).to_le_bytes());
            new_data[mpo..mpo + encoded.len()].copy_from_slice(&encoded);
            new_data[0x18..0x20].copy_from_slice(&((next_vcn + clusters - 1) as i64).to_le_bytes());
            for off in [0x28usize, 0x30, 0x38] {
                new_data[off..off + 8].copy_from_slice(&new_bytes.to_le_bytes());
            }

            // `$MFT`'s `$FILE_NAME` duplicates its stream sizes. Leaving
            // these at the initial extent makes the record internally
            // inconsistent even though its `$DATA` run list is correct.
            let file_names: Vec<_> = attr_io::iter_attributes(record)
                .filter(|attr| attr.type_code == AttrType::FileName as u32 && attr.is_resident)
                .collect();
            for file_name in file_names {
                let value = file_name.attr_offset
                    + file_name
                        .resident_value_offset
                        .ok_or(Error::io("$MFT:$FILE_NAME has no resident value offset"))?
                        as usize;
                if value + 56 > record.len() {
                    return Err(Error::io("$MFT:$FILE_NAME value is truncated"));
                }
                record[value + 40..value + 48].copy_from_slice(&new_bytes.to_le_bytes());
                record[value + 48..value + 56].copy_from_slice(&new_bytes.to_le_bytes());
            }

            crate::attr_resize::replace_attribute(record, data.attr_offset, &new_data)?;

            let bitmap = attr_io::find_attribute(record, AttrType::Bitmap, None)
                .ok_or(Error::io("$MFT has no unnamed $Bitmap"))?;
            if bitmap.is_resident {
                return Err(Error::io(
                    "growing a resident $MFT:$Bitmap is not supported",
                ));
            }
            let allocated = u64::from_le_bytes(
                record[bitmap.attr_offset + 0x28..bitmap.attr_offset + 0x30]
                    .try_into()
                    .expect("eight bytes"),
            );
            if declared_len > allocated {
                return Err(Error::no_space("$MFT:$Bitmap backing allocation is full"));
            }
            // Lengthened only, never shortened: a bitmap that already
            // describes the new records keeps the length it had.
            for off in [0x30usize, 0x38] {
                let field = bitmap.attr_offset + off..bitmap.attr_offset + off + 8;
                let current =
                    u64::from_le_bytes(record[field.clone()].try_into().expect("eight bytes"));
                record[field].copy_from_slice(&current.max(declared_len).to_le_bytes());
            }
            Ok(())
        })
    })();

    if let Err(error) = result {
        // Record zero may name the extent already. [MacOS-NTFS-Writer patch 17]
        if error.wrote() {
            return Err(error
                .map_message(|m| format!("{m}; the space for $MFT stays allocated for safety")));
        }
        if let Err(rollback) = crate::bitmap::free_io(io, &volume_bitmap, lcn, clusters) {
            return Err(error
                .map_message(|m| format!("{m}; also failed to release $MFT growth: {rollback}")));
        }
        return Err(error);
    }
    // Record zero now owns the new extent. Never free it after this point;
    // a mirror-sync error is reportable, but rolling back only the cluster
    // bits would make the live run list point at free space.
    crate::mft_io::sync_mftmirr_record_io(io, MFT_RECORD_NUMBER)
}

/// The cluster after the last run that has any, or `otherwise`.
fn after_last_run(runs: &[DataRun], otherwise: u64) -> u64 {
    runs.iter()
        .rev()
        .find_map(|r| r.lcn?.checked_add(r.length))
        .unwrap_or(otherwise)
}

/// Write zeros over `len` bytes at `at`, a piece at a time, and flush them.
fn zero_io<T: BlockIo + ?Sized>(io: &mut T, at: u64, len: u64) -> Result<(), Error> {
    const PIECE: u64 = 1 << 20;
    let zeros = vec![0u8; len.min(PIECE) as usize];
    let mut done = 0;
    while done < len {
        let n = (len - done).min(PIECE);
        io.write_all_at(at + done, &zeros[..n as usize])?;
        done += n;
    }
    Ok(io.sync()?)
}

/// `bm`, with clusters enough for the bits of the most records one growth
/// adds. The bitmap of a volume this crate formats is one cluster, so without
/// this a volume stopped at the 32,768 files that cluster describes (4,096
/// where a cluster is 512 bytes). Only the allocation grows here; the length
/// follows with the records. [MacOS-NTFS-Writer patch 22]
fn with_room_for_growth_io<T: BlockIo + ?Sized>(
    io: &mut T,
    bm: MftBitmap,
) -> Result<MftBitmap, Error> {
    let MftBitmapLayout::NonResident { runs, .. } = &bm.layout else {
        return Ok(bm);
    };
    let params = bm.params;
    let have: u64 = runs.iter().map(|r| r.length).sum();
    let wanted = (bm.records / 8).clamp(RECORDS_PER_GROWTH, MAX_RECORDS_PER_GROWTH);
    // Whole clusters of records, so a little more than `wanted`.
    let records = bm.records + wanted + params.cluster_size / params.file_record_size;
    let need = (records.div_ceil(64) * 8).div_ceil(params.cluster_size);
    if need <= have {
        return Ok(bm);
    }
    let volume_bitmap = crate::bitmap::locate_bitmap_io(io)?;
    let hint = after_last_run(runs, params.mft_lcn);
    // As much again, so that record zero names few runs, or just enough.
    let mut found = None;
    for clusters in [have.max(need - have), need - have] {
        found = crate::bitmap::find_free_run_io(io, &volume_bitmap, clusters, hint)?
            .map(|lcn| (lcn, clusters));
        if found.is_some() {
            break;
        }
    }
    let (lcn, clusters) = found.ok_or_else(|| {
        Error::no_space(format!(
            "no contiguous free run of {} clusters for $MFT:$Bitmap growth",
            need - have
        ))
    })?;
    let mut runs = runs.clone();
    match runs.last_mut() {
        Some(last) if last.lcn.is_some_and(|old| old + last.length == lcn) => {
            last.length += clusters
        }
        _ => runs.push(DataRun {
            starting_vcn: have,
            length: clusters,
            lcn: Some(lcn),
        }),
    }
    let span = clusters * params.cluster_size;
    let at = crate::mft_io::cluster_span(&params, lcn, 0, 0, span, io.size())?;
    crate::bitmap::allocate_io(io, &volume_bitmap, lcn, clusters)?;
    let result = zero_io(io, at, span).and_then(|()| {
        update_mft_record_io(io, MFT_RECORD_NUMBER, |record| {
            let bitmap = attr_io::find_attribute(record, AttrType::Bitmap, None)
                .ok_or(Error::io("$MFT has no unnamed $Bitmap"))?;
            let mpo = bitmap
                .non_resident_mapping_pairs_offset
                .ok_or(Error::io("$MFT:$Bitmap has no mapping-pairs offset"))?
                as usize;
            let encoded = data_runs::encode_runs(&runs)?;
            let mut attr = record[bitmap.attr_offset..bitmap.attr_offset + mpo].to_vec();
            attr.extend_from_slice(&encoded);
            attr.resize(crate::record_build::align8(attr.len()), 0);
            let len = attr.len() as u32;
            attr[4..8].copy_from_slice(&len.to_le_bytes());
            attr[0x18..0x20].copy_from_slice(&(have + clusters - 1).to_le_bytes());
            let allocated = (have + clusters) * params.cluster_size;
            attr[0x28..0x30].copy_from_slice(&allocated.to_le_bytes());
            crate::attr_resize::replace_attribute(record, bitmap.attr_offset, &attr)
        })
    });
    if let Err(error) = result {
        // As `grow_io`: record zero may name the clusters already.
        if error.wrote() {
            return Err(error.map_message(|m| {
                format!("{m}; the space for $MFT:$Bitmap stays allocated for safety")
            }));
        }
        if let Err(rollback) = crate::bitmap::free_io(io, &volume_bitmap, lcn, clusters) {
            return Err(error.map_message(|m| {
                format!("{m}; also failed to release $MFT:$Bitmap growth: {rollback}")
            }));
        }
        return Err(error);
    }
    crate::mft_io::sync_mftmirr_record_io(io, MFT_RECORD_NUMBER)?;
    locate_io(io)
}

/// Count free MFT record slots in `$MFT:$Bitmap`.
pub fn count_free(image: &Path, bm: &MftBitmap) -> Result<u64, Error> {
    let mut io = PathIo::open_ro(image)?;
    count_free_io(&mut io, bm)
}

pub fn count_free_io<T: BlockIo + ?Sized>(io: &mut T, bm: &MftBitmap) -> Result<u64, Error> {
    // One loop for both layouts: `read_bitmap_bytes_io` is the only reader
    // of either, and the limit is the allocator's, so this cannot drift
    // away from what the allocator sees.
    let limit = bm.record_limit();
    let mut set: u64 = 0;
    let (mut i, end) = (0, limit.div_ceil(8));
    while i < end {
        for mut byte in read_bitmap_bytes_io(io, bm, i, end)? {
            // Bits past the limit in the last byte name no record.
            let bits_here = (limit - i * 8).min(8);
            if bits_here < 8 {
                byte &= (1u8 << bits_here) - 1;
            }
            set += byte.count_ones() as u64;
            i += 1;
        }
    }
    Ok(limit.saturating_sub(set))
}

/// Mark MFT record `n` as allocated (set bit = 1).
pub fn allocate(image: &Path, bm: &MftBitmap, n: u64) -> Result<(), Error> {
    let mut io = PathIo::open_rw(image)?;
    crate::fsck::refuse_hibernated_io(&mut io, "a write to the volume")?;
    allocate_io(&mut io, bm, n)
}

pub fn allocate_io<T: BlockIo + ?Sized>(io: &mut T, bm: &MftBitmap, n: u64) -> Result<(), Error> {
    mutate_bit_io(io, bm, n, true)
}

/// Mark MFT record `n` as free (set bit = 0).
pub fn free(image: &Path, bm: &MftBitmap, n: u64) -> Result<(), Error> {
    let mut io = PathIo::open_rw(image)?;
    crate::fsck::refuse_hibernated_io(&mut io, "a write to the volume")?;
    free_io(&mut io, bm, n)
}

pub fn free_io<T: BlockIo + ?Sized>(io: &mut T, bm: &MftBitmap, n: u64) -> Result<(), Error> {
    mutate_bit_io(io, bm, n, false)
}

fn mutate_bit_io<T: BlockIo + ?Sized>(
    io: &mut T,
    bm: &MftBitmap,
    n: u64,
    set: bool,
) -> Result<(), Error> {
    let byte_idx = n / 8;
    let bit = (n % 8) as u8;
    let mut byte = read_bitmap_byte_io(io, bm, byte_idx)?;
    let cur = (byte >> bit) & 1 != 0;
    if set && cur {
        return Err(Error::io(format!("MFT record {n} already allocated")));
    }
    if !set && !cur {
        return Err(Error::io(format!("MFT record {n} already free")));
    }
    if set {
        byte |= 1 << bit;
    } else {
        byte &= !(1 << bit);
    }
    write_bitmap_byte_io(io, bm, byte_idx, byte)
}

/// The bitmap's bytes from `from` on and before `end`: at least one, and as
/// many as are in one cluster, 64 KiB at most. Each byte was read by itself,
/// and once for each of its bits, so that every new file on a volume of
/// 100,000 took as many reads to find its record. [MacOS-NTFS-Writer patch 23]
fn read_bitmap_bytes_io<T: BlockIo + ?Sized>(
    io: &mut T,
    bm: &MftBitmap,
    from: u64,
    end: u64,
) -> Result<Vec<u8>, Error> {
    let MftBitmapLayout::NonResident { runs, .. } = &bm.layout else {
        return Ok(vec![read_bitmap_byte_io(io, bm, from)?]);
    };
    let left = bm.params.cluster_size - from % bm.params.cluster_size;
    let mut bytes = vec![0u8; left.min(64 << 10).min(end - from) as usize];
    let (_, at) = disk_offset_for_byte(bm, runs, from, io.size())?;
    io.read_exact_at(at, &mut bytes)
        .map_err(|e| format!("read mftbm: {e}"))?;
    Ok(bytes)
}

fn read_bitmap_byte_io<T: BlockIo + ?Sized>(
    io: &mut T,
    bm: &MftBitmap,
    byte_idx: u64,
) -> Result<u8, Error> {
    match &bm.layout {
        MftBitmapLayout::Resident {
            data_offset_in_record,
            value_length,
            ..
        } => {
            let i = byte_idx as usize;
            if i >= *value_length {
                return Err(Error::io(format!(
                    "byte_idx {i} past resident bitmap length {value_length}"
                )));
            }
            // Read through to $MFT's own record — the same record
            // `write_bitmap_byte_io` writes to. Reading a snapshot taken at
            // `locate_io` time instead would not see our own writes.
            let (_, record) = read_mft_record_io(io, MFT_RECORD_NUMBER)?;
            record
                .get(data_offset_in_record + i)
                .copied()
                .ok_or_else(|| Error::io(format!("byte_idx {byte_idx} past record end")))
        }
        MftBitmapLayout::NonResident { runs, .. } => {
            let (_, disk_offset) = disk_offset_for_byte(bm, runs, byte_idx, io.size())?;
            let mut b = [0u8; 1];
            io.read_exact_at(disk_offset, &mut b)
                .map_err(|e| format!("read mftbm: {e}"))?;
            Ok(b[0])
        }
    }
}

fn write_bitmap_byte_io<T: BlockIo + ?Sized>(
    io: &mut T,
    bm: &MftBitmap,
    byte_idx: u64,
    v: u8,
) -> Result<(), Error> {
    match &bm.layout {
        MftBitmapLayout::Resident {
            data_offset_in_record,
            ..
        } => {
            // Resident — patch the bitmap inside $MFT's own record.
            let dor = *data_offset_in_record;
            update_mft_record_io(io, MFT_RECORD_NUMBER, |record| {
                let i = dor + byte_idx as usize;
                if i >= record.len() {
                    return Err(Error::io(format!("byte_idx {byte_idx} past record end")));
                }
                record[i] = v;
                Ok(())
            })
        }
        MftBitmapLayout::NonResident { runs, .. } => {
            let (_, disk_offset) = disk_offset_for_byte(bm, runs, byte_idx, io.size())?;
            io.write_all_at(disk_offset, &[v])
                .map_err(|e| format!("write mftbm: {e}"))?;
            Ok(io.sync()?)
        }
    }
}

/// Write `bytes` into the non-resident bitmap from byte `from` on, a cluster
/// at a time, and flush them once.
fn write_bitmap_bytes_io<T: BlockIo + ?Sized>(
    io: &mut T,
    bm: &MftBitmap,
    from: u64,
    bytes: &[u8],
) -> Result<(), Error> {
    let MftBitmapLayout::NonResident { runs, .. } = &bm.layout else {
        return Err(Error::io("a resident $MFT:$Bitmap has no clusters"));
    };
    let mut done = 0;
    while done < bytes.len() {
        let at = from + done as u64;
        let left = (bm.params.cluster_size - at % bm.params.cluster_size) as usize;
        let n = left.min(bytes.len() - done);
        let (_, disk) = disk_offset_for_byte(bm, runs, at, io.size())?;
        io.write_all_at(disk, &bytes[done..done + n])
            .map_err(|e| format!("write mftbm: {e}"))?;
        done += n;
    }
    Ok(io.sync()?)
}

/// `device_bytes`: see `bitmap::map_bitmap_range`. This path is reachable
/// from `allocate_io` / `free_io`, so the bound decides where an MFT
/// record allocation may write.
fn disk_offset_for_byte(
    bm: &MftBitmap,
    runs: &[DataRun],
    byte_idx: u64,
    device_bytes: u64,
) -> Result<(DataRun, u64), Error> {
    let vcn = byte_idx / bm.params.cluster_size;
    let off_in_cluster = byte_idx % bm.params.cluster_size;
    let run = runs
        .iter()
        .find(|r| vcn >= r.starting_vcn && vcn < r.starting_vcn + r.length)
        .copied()
        .ok_or_else(|| {
            Error::io(format!(
                "byte_idx {byte_idx} (VCN {vcn}) not mapped in $MFT:$Bitmap"
            ))
        })?;
    let lcn = run.lcn.ok_or(Error::io("sparse $MFT bitmap run"))?;
    // Checked and bounded by the volume; see `mft_io::cluster_span`.
    let disk = crate::mft_io::cluster_span(
        &bm.params,
        lcn,
        vcn - run.starting_vcn,
        off_in_cluster,
        1,
        device_bytes,
    )?;
    Ok((run, disk))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::mft_io::BootParams;

    fn params(cluster_size: u64) -> BootParams {
        BootParams {
            bytes_per_sector: 512,
            sectors_per_cluster: cluster_size / 512,
            cluster_size,
            mft_lcn: 0,
            mft_mirror_lcn: 2,
            file_record_size: 1024,
            // A real boot sector always says how big the volume is,
            // and cluster_span judges every transfer against it. 512 MiB
            // at 512-byte sectors is larger than anything these tests
            // address, so the bound is present without being the thing
            // under test.
            total_sectors: 1 << 20,
            serial_number: 0,
            index_block_size: 4096,
            oem_id: *b"NTFS    ",
        }
    }

    /// `count_free_io` reads one byte per eight bits of this, one
    /// device read each, and the declared count is
    /// `$MFT:$Bitmap`'s `data_length` times eight with nothing tying it
    /// to `$MFT`. At the field's maximum that is 2^61 iterations.
    ///
    /// A bit describes a record, and a record occupies
    /// `file_record_size` bytes of a volume that has only so many.
    #[test]
    fn a_bitmap_claiming_more_records_than_the_volume_holds_is_capped() {
        let mut p = params(4096);
        p.total_sectors = 32768; // 16 MiB at 512-byte sectors
        let capacity = 16 * 1024 * 1024 / 1024; // 16384 records

        let hostile = MftBitmap {
            params: p,
            layout: MftBitmapLayout::NonResident {
                runs: Vec::new(),
                total_bits: u64::MAX / 8,
            },
            records: u64::MAX,
        };
        assert_eq!(hostile.total_bits(), capacity);

        // A plausible count is left alone, padding and all.
        let ordinary = MftBitmap {
            params: p,
            layout: MftBitmapLayout::Resident {
                data_offset_in_record: 0,
                value_length: 8,
                total_bits: 64,
            },
            records: u64::MAX,
        };
        assert_eq!(ordinary.total_bits(), 64);

        // And a volume that does not say how big it is cannot judge.
        let mut silent = params(4096);
        silent.total_sectors = 0;
        let unknown = MftBitmap {
            params: silent,
            layout: MftBitmapLayout::NonResident {
                runs: Vec::new(),
                total_bits: 1_000_000,
            },
            records: u64::MAX,
        };
        assert_eq!(unknown.total_bits(), 1_000_000);
    }

    fn run(starting_vcn: u64, length: u64, lcn: u64) -> DataRun {
        DataRun {
            starting_vcn,
            length,
            lcn: Some(lcn),
        }
    }

    fn sparse_run(starting_vcn: u64, length: u64) -> DataRun {
        DataRun {
            starting_vcn,
            length,
            lcn: None,
        }
    }

    fn bm(cluster_size: u64) -> MftBitmap {
        MftBitmap {
            params: params(cluster_size),
            layout: MftBitmapLayout::Resident {
                data_offset_in_record: 0,
                value_length: 0,
                total_bits: 0,
            },
            records: 0,
        }
    }

    // --- disk_offset_for_byte ---

    #[test]
    fn disk_offset_first_byte_in_first_run() {
        // cluster_size=512, byte 0 → VCN 0, lcn=10 → disk = 10*512 + 0 = 5120
        let b = bm(512);
        let runs = vec![run(0, 4, 10)];
        let (_, disk) = disk_offset_for_byte(&b, &runs, 0, u64::MAX).unwrap();
        assert_eq!(disk, 10 * 512);
    }

    #[test]
    fn disk_offset_byte_within_cluster() {
        // cluster_size=512, byte 7 → VCN 0, off_in_cluster=7, disk = 10*512 + 7
        let b = bm(512);
        let runs = vec![run(0, 4, 10)];
        let (_, disk) = disk_offset_for_byte(&b, &runs, 7, u64::MAX).unwrap();
        assert_eq!(disk, 10 * 512 + 7);
    }

    #[test]
    fn disk_offset_second_cluster() {
        // byte 512 → VCN 1 (cluster_size=512), lcn=10+1=11, disk = 11*512 + 0
        let b = bm(512);
        let runs = vec![run(0, 4, 10)];
        let (_, disk) = disk_offset_for_byte(&b, &runs, 512, u64::MAX).unwrap();
        assert_eq!(disk, 11 * 512);
    }

    #[test]
    fn disk_offset_second_run() {
        // Two runs: VCN 0-3 → lcn 10, VCN 4-7 → lcn 20
        // byte 4*512 → VCN 4, in second run, lcn=20, disk = 20*512
        let b = bm(512);
        let runs = vec![run(0, 4, 10), run(4, 4, 20)];
        let (_, disk) = disk_offset_for_byte(&b, &runs, 4 * 512, u64::MAX).unwrap();
        assert_eq!(disk, 20 * 512);
    }

    #[test]
    fn disk_offset_unmapped_byte_errors() {
        let b = bm(512);
        let runs = vec![run(0, 4, 10)]; // only covers VCNs 0-3
        assert!(disk_offset_for_byte(&b, &runs, 4 * 512, u64::MAX).is_err());
    }

    #[test]
    fn disk_offset_sparse_run_errors() {
        let b = bm(512);
        let runs = vec![sparse_run(0, 4)];
        assert!(disk_offset_for_byte(&b, &runs, 0, u64::MAX).is_err());
    }

    /// THE DEVICE, NOT THE CLAIM. `cluster_span` bounds a transfer by the
    /// smaller of the boot sector's volume size and the device's real
    /// size, and this path used to pass `u64::MAX` for the second -- so a
    /// volume claiming more than the device holds was checked against its
    /// own claim (#241). Reachable from `allocate_io` / `free_io`: the
    /// bound decides where an MFT record allocation may write.
    #[test]
    fn a_bitmap_byte_past_the_end_of_the_device_is_refused() {
        let b = bm(512);
        let runs = vec![DataRun {
            starting_vcn: 0,
            length: 4,
            lcn: Some(100),
        }];
        // Inside the volume as the boot sector describes it...
        let (_, disk) = disk_offset_for_byte(&b, &runs, 0, u64::MAX).unwrap();
        assert_eq!(disk, 100 * b.params.cluster_size);
        // ...and outside a device that stops before it.
        let err = disk_offset_for_byte(&b, &runs, 0, disk).unwrap_err();
        assert!(
            err.contains("a transfer spans"),
            "a byte past the device's end must be refused, got: {err}"
        );
    }

    // -------------------------------------------------------------------------
    // In-memory BlockIo for public-API tests.
    // -------------------------------------------------------------------------

    use crate::block_io::BlockIo;
    use crate::data_runs::DataRun;
    use crate::test_image::ScratchVolume;

    // A 2 KiB toy device holding one non-resident `$MFT:$Bitmap`; it holds
    // no volume image. Formatted volumes use `ScratchVolume`, on disk.
    struct MemDev {
        buf: Vec<u8>,
    }
    impl MemDev {
        fn new(size: usize) -> Self {
            Self {
                buf: vec![0u8; size],
            }
        }
    }
    impl BlockIo for MemDev {
        fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), String> {
            let off = offset as usize;
            if off + buf.len() > self.buf.len() {
                return Err(format!("read past end: off={off} len={}", buf.len()));
            }
            buf.copy_from_slice(&self.buf[off..off + buf.len()]);
            Ok(())
        }
        fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), String> {
            let off = offset as usize;
            if off + buf.len() > self.buf.len() {
                return Err(format!("write past end: off={off} len={}", buf.len()));
            }
            self.buf[off..off + buf.len()].copy_from_slice(buf);
            Ok(())
        }
        fn size(&self) -> u64 {
            self.buf.len() as u64
        }
    }

    /// A formatted volume whose `$MFT:$Bitmap` has been rewritten as a
    /// **resident** attribute, with `bitmap_bytes` as its value (one bit
    /// per MFT record, LSB first).
    ///
    /// `mkfs` only ever emits the non-resident form, so the resident
    /// layout is unreachable from anything this crate produces and has to
    /// be built by hand to be exercised at all. Everything below goes
    /// through the real `locate_io`, so the layout under test is the one
    /// a foreign volume would hand us.
    fn resident_bitmap_volume(bitmap_bytes: &[u8]) -> ScratchVolume {
        const SIZE: u64 = 64 * 1024 * 1024;
        let mut dev = ScratchVolume::new("mft-bitmap", SIZE);
        crate::mkfs::format_filesystem(&mut dev as &mut dyn BlockIo, SIZE, 4096, 4096, None, None)
            .expect("format_filesystem");

        update_mft_record_io(&mut dev, MFT_RECORD_NUMBER, |record| {
            let old = attr_io::find_attribute(record, AttrType::Bitmap, None)
                .ok_or_else(|| "$MFT has no unnamed $Bitmap".to_string())?;
            let resident = crate::record_build::build_resident_unnamed_attribute(
                AttrType::Bitmap as u32,
                old.attribute_id,
                bitmap_bytes,
            )?;
            crate::attr_resize::replace_attribute(record, old.attr_offset, &resident)
        })
        .expect("rewrite $MFT:$Bitmap as resident");

        dev
    }

    /// Records 0..24 in use (the system files `mkfs` writes), 24..64 free.
    const SYSTEM_RECORDS_IN_USE: [u8; 8] = [0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00, 0x00];

    /// A volume whose `$MFT:$Bitmap` is resident with value `bytes`, plus
    /// the `MftBitmap` `locate_io` derives from it. Both halves are needed:
    /// the resident layout addresses `$MFT`'s record, so the reads and the
    /// writes below are real I/O against `dev`.
    fn resident_bm(bytes: &[u8]) -> (ScratchVolume, MftBitmap) {
        let mut dev = resident_bitmap_volume(bytes);
        let bm_val = locate_io(&mut dev).expect("locate resident $MFT:$Bitmap");
        (dev, bm_val)
    }

    /// Non-resident MftBitmap whose bitmap data is at disk byte 0
    /// (LCN 0, cluster_size = 512 for easy byte arithmetic).
    fn nonresident_bm(n_bitmap_bytes: u64) -> (MemDev, MftBitmap) {
        let cluster_size = 512u64;
        let dev = MemDev::new((cluster_size * 4) as usize);
        let bm_val = MftBitmap {
            params: params(cluster_size),
            layout: MftBitmapLayout::NonResident {
                runs: vec![DataRun {
                    starting_vcn: 0,
                    length: 4,
                    lcn: Some(0),
                }],
                total_bits: n_bitmap_bytes * 8,
            },
            records: n_bitmap_bytes * 8,
        };
        (dev, bm_val)
    }

    // -------------------------------------------------------------------------
    // Growth. [MacOS-NTFS-Writer patch 22]
    // -------------------------------------------------------------------------

    /// The search finds what one that looks at each bit by itself finds, from
    /// any start, also across clusters, and the count agrees.
    #[test]
    fn the_search_agrees_with_one_bit_at_a_time() {
        let mut dev = just_before_the_bitmap_grows();
        find_or_grow_free_record_io(&mut dev, 0).unwrap();
        let bm = locate_io(&mut dev).unwrap();
        let total = bm.record_limit();
        assert!(total > 8 * bm.params.cluster_size, "{total}");
        let slow = |dev: &mut ScratchVolume, hint: u64| {
            (hint.max(24)..total).chain(24..hint.min(total)).find(|&n| !is_allocated_io(dev, &bm, n).unwrap())
        };
        let last = total - 1;
        for free in [&[][..], &[24], &[31, 32], &[4095, 4096], &[last], &[30, 4097, last]] {
            mark_user_records(&mut dev, true);
            let spare = count_free_io(&mut dev, &bm).unwrap();
            for &n in free {
                free_io(&mut dev, &bm, n).unwrap();
            }
            assert_eq!(count_free_io(&mut dev, &bm).unwrap(), spare + free.len() as u64);
            for hint in [0, 24, 25, 30, 31, 32, 33, 4095, 4096, 4097, last, total, total + 9] {
                let got = find_free_record_from_io(&mut dev, &bm, hint, 24).unwrap();
                assert_eq!(got, slow(&mut dev, hint), "free {free:?}, from {hint}");
            }
        }
    }

    /// Set or clear the bit of every record from 24 on that `$MFT` holds.
    fn mark_user_records<T: BlockIo>(dev: &mut T, used: bool) {
        let bm = locate_io(dev).unwrap();
        let bytes = vec![if used { 0xFF } else { 0 }; (bm.record_limit().div_ceil(8) - 3) as usize];
        write_bitmap_bytes_io(dev, &bm, 3, &bytes).unwrap();
    }

    /// A volume whose next growth of `$MFT` grows `$MFT:$Bitmap` too.
    pub(crate) fn just_before_the_bitmap_grows() -> ScratchVolume {
        let mut dev = ScratchVolume::new("bitmap-full", 16 << 20);
        crate::mkfs::format_filesystem(&mut dev, 16 << 20, 512, 1024, None, Some(7)).unwrap();
        loop {
            mark_user_records(&mut dev, true);
            let mut next = dev.clone();
            let before = locate_io(&mut next).unwrap();
            let (after, _) = find_or_grow_free_record_io(&mut next, 0).unwrap();
            let clusters = |bm: &MftBitmap| match &bm.layout {
                MftBitmapLayout::NonResident { runs, .. } => runs.iter().map(|r| r.length).sum(),
                MftBitmapLayout::Resident { .. } => 0u64,
            };
            if clusters(&after) > clusters(&before) {
                return dev;
            }
            dev = next;
        }
    }

    /// [MacOS-NTFS-Writer patch 26]
    #[test]
    fn an_mft_with_a_list_is_not_made_longer() {
        let mut dev = just_before_the_bitmap_grows();
        update_mft_record_io(&mut dev, MFT_RECORD_NUMBER, |record| {
            // An empty, resident `$ATTRIBUTE_LIST` after `$STANDARD_INFORMATION`.
            let at = u16::from_le_bytes([record[0x14], record[0x15]]) as usize;
            let at = at + u32::from_le_bytes(record[at + 4..at + 8].try_into().unwrap()) as usize;
            let used = u32::from_le_bytes(record[0x18..0x1c].try_into().unwrap()) as usize;
            record.copy_within(at..used, at + 24);
            record[at..at + 24].fill(0);
            record[at..at + 4].copy_from_slice(&0x20u32.to_le_bytes());
            record[at + 4..at + 8].copy_from_slice(&24u32.to_le_bytes());
            record[at + 0x14] = 24;
            record[0x18..0x1c].copy_from_slice(&(used as u32 + 24).to_le_bytes());
            Ok(())
        })
        .unwrap();
        let before = dev.clone();
        let Err(error) = find_or_grow_free_record_io(&mut dev, 0) else { panic!("grew") };
        assert!(error.contains("too many pieces"), "{error}");
        let (mut a, mut b) = (vec![0; 16 << 20], vec![0; 16 << 20]);
        dev.read_exact_at(0, &mut a).unwrap();
        before.clone().read_exact_at(0, &mut b).unwrap();
        assert!(a == b, "nothing was written");
    }

    /// `$MFT` grows past the records its first bitmap describes (4,096 in a
    /// 512-byte cluster, 32,768 in 4 KiB), also when something always takes
    /// the cluster after it, and the volume still checks clean.
    #[test]
    fn mft_grows_past_its_first_bitmap_and_in_pieces() {
        for (cluster, records, in_pieces) in
            [(512, 10_000, false), (512, 10_000, true), (4096, 40_000, false), (4096, 40_000, true)]
        {
            let what = format!("{cluster}-byte clusters, in pieces: {in_pieces}");
            const SIZE: u64 = 128 << 20;
            let mut dev = ScratchVolume::new("mft-growth", SIZE);
            crate::mkfs::format_filesystem(&mut dev, SIZE, cluster, 1024, None, Some(7)).unwrap();
            let mut taken = Vec::new();
            loop {
                let bm = locate_io(&mut dev).unwrap();
                if bm.record_limit() > records {
                    break;
                }
                mark_user_records(&mut dev, true);
                // A few of the first 24, which no file is given.
                let spare = count_free_io(&mut dev, &bm).unwrap();
                let (grown, record) = find_or_grow_free_record_io(&mut dev, 0)
                    .unwrap_or_else(|e| panic!("{what}: at {} records: {e}", bm.record_limit()));
                assert!(record >= bm.record_limit() && record < grown.record_limit(), "{what}");
                let new = grown.record_limit() - bm.record_limit();
                assert_eq!(count_free_io(&mut dev, &grown).unwrap(), spare + new, "{what}");
                if in_pieces {
                    let (_, record0) = read_mft_record_io(&mut dev, 0).unwrap();
                    let after = after_last_run(&mft_data(&record0).unwrap().0, 0);
                    let volume = crate::bitmap::locate_bitmap_io(&mut dev).unwrap();
                    if !crate::bitmap::is_allocated_io(&mut dev, &volume, after).unwrap() {
                        crate::bitmap::allocate_io(&mut dev, &volume, after, 1).unwrap();
                        taken.push(after);
                    }
                }
            }
            mark_user_records(&mut dev, false);
            let volume = crate::bitmap::locate_bitmap_io(&mut dev).unwrap();
            for lcn in taken {
                crate::bitmap::free_io(&mut dev, &volume, lcn, 1).unwrap();
            }
            let report = crate::fsck::check_io(&mut dev).unwrap();
            assert!(report.findings.is_empty(), "{what}: {:?}", report.findings);
        }
    }

    // -------------------------------------------------------------------------
    // is_allocated_io — Resident layout.
    // -------------------------------------------------------------------------

    #[test]
    fn is_allocated_resident_set_bit_returns_true() {
        let (mut dev, bm_val) = resident_bm(&[0b0010_0000]); // bit 5 set = record 5 allocated
        assert!(is_allocated_io(&mut dev, &bm_val, 5).unwrap());
        assert!(!is_allocated_io(&mut dev, &bm_val, 4).unwrap());
        assert!(!is_allocated_io(&mut dev, &bm_val, 6).unwrap());
    }

    #[test]
    fn is_allocated_resident_all_bits_set() {
        let (mut dev, bm_val) = resident_bm(&[0xFF]);
        for n in 0..8u64 {
            assert!(is_allocated_io(&mut dev, &bm_val, n).unwrap(), "record {n}");
        }
    }

    #[test]
    fn is_allocated_resident_bit_in_second_byte() {
        // byte[1] bit 2 = record 10
        let (mut dev, bm_val) = resident_bm(&[0x00, 0b0000_0100]);
        assert!(!is_allocated_io(&mut dev, &bm_val, 8).unwrap());
        assert!(!is_allocated_io(&mut dev, &bm_val, 9).unwrap());
        assert!(is_allocated_io(&mut dev, &bm_val, 10).unwrap());
        assert!(!is_allocated_io(&mut dev, &bm_val, 11).unwrap());
    }

    // -------------------------------------------------------------------------
    // count_free_io — Resident layout.
    // -------------------------------------------------------------------------

    #[test]
    fn count_free_resident_all_free() {
        let (mut dev, bm_val) = resident_bm(&[0x00, 0x00]); // 16 bits, all free
        assert_eq!(count_free_io(&mut dev, &bm_val).unwrap(), 16);
    }

    #[test]
    fn count_free_resident_all_allocated() {
        let (mut dev, bm_val) = resident_bm(&[0xFF, 0xFF]);
        assert_eq!(count_free_io(&mut dev, &bm_val).unwrap(), 0);
    }

    #[test]
    fn count_free_resident_known_mixed_pattern() {
        // 0b1100_1100 → 4 set; 0b1010_1010 → 4 set; 8 free of 16.
        let (mut dev, bm_val) = resident_bm(&[0b1100_1100, 0b1010_1010]);
        assert_eq!(count_free_io(&mut dev, &bm_val).unwrap(), 8);
    }

    // -------------------------------------------------------------------------
    // find_free_record_io — Resident layout.
    // -------------------------------------------------------------------------

    #[test]
    fn find_free_resident_all_free_returns_hint() {
        let (mut dev, bm_val) = resident_bm(&[0x00, 0x00]);
        assert_eq!(find_free_record_io(&mut dev, &bm_val, 0).unwrap(), Some(0));
        assert_eq!(find_free_record_io(&mut dev, &bm_val, 5).unwrap(), Some(5));
    }

    #[test]
    fn find_free_resident_skips_allocated_bits() {
        // bits 0..4 set (0b0000_1111), bit 4 free
        let (mut dev, bm_val) = resident_bm(&[0b0000_1111]);
        assert_eq!(find_free_record_io(&mut dev, &bm_val, 0).unwrap(), Some(4));
    }

    #[test]
    fn find_free_resident_wraps_around() {
        // bits 4..8 set, bits 0..4 free; hint=4 → wraps → returns 0
        let (mut dev, bm_val) = resident_bm(&[0b1111_0000]);
        assert_eq!(find_free_record_io(&mut dev, &bm_val, 4).unwrap(), Some(0));
    }

    #[test]
    fn find_free_resident_all_allocated_returns_none() {
        let (mut dev, bm_val) = resident_bm(&[0xFF, 0xFF]);
        assert_eq!(find_free_record_io(&mut dev, &bm_val, 0).unwrap(), None);
    }

    #[test]
    fn find_free_resident_single_free_bit() {
        // Only bit 3 is free
        let (mut dev, bm_val) = resident_bm(&[0b1111_0111]);
        assert_eq!(find_free_record_io(&mut dev, &bm_val, 0).unwrap(), Some(3));
    }

    // -------------------------------------------------------------------------
    // allocate_io / free_io — NonResident layout (real byte I/O through MemDev).
    // -------------------------------------------------------------------------

    #[test]
    fn allocate_nonresident_sets_bit_readable_via_is_allocated() {
        let (mut dev, bm_val) = nonresident_bm(4);
        allocate_io(&mut dev, &bm_val, 5).unwrap();
        assert!(is_allocated_io(&mut dev, &bm_val, 5).unwrap());
        assert!(!is_allocated_io(&mut dev, &bm_val, 4).unwrap());
        assert!(!is_allocated_io(&mut dev, &bm_val, 6).unwrap());
    }

    #[test]
    fn free_nonresident_clears_previously_allocated_bit() {
        let (mut dev, bm_val) = nonresident_bm(4);
        allocate_io(&mut dev, &bm_val, 7).unwrap();
        free_io(&mut dev, &bm_val, 7).unwrap();
        assert!(!is_allocated_io(&mut dev, &bm_val, 7).unwrap());
    }

    #[test]
    fn allocate_nonresident_rejects_already_allocated() {
        let (mut dev, bm_val) = nonresident_bm(4);
        allocate_io(&mut dev, &bm_val, 3).unwrap();
        let err = allocate_io(&mut dev, &bm_val, 3).unwrap_err();
        assert!(err.contains("already allocated"), "{err}");
    }

    #[test]
    fn free_nonresident_rejects_already_free() {
        let (mut dev, bm_val) = nonresident_bm(4);
        let err = free_io(&mut dev, &bm_val, 3).unwrap_err();
        assert!(err.contains("already free"), "{err}");
    }

    #[test]
    fn count_free_nonresident_decreases_after_allocations() {
        let (mut dev, bm_val) = nonresident_bm(4); // 32 bits total
        allocate_io(&mut dev, &bm_val, 0).unwrap();
        allocate_io(&mut dev, &bm_val, 1).unwrap();
        allocate_io(&mut dev, &bm_val, 5).unwrap();
        assert_eq!(count_free_io(&mut dev, &bm_val).unwrap(), 29);
    }

    #[test]
    fn allocate_free_roundtrip_across_byte_boundary() {
        let (mut dev, bm_val) = nonresident_bm(4);
        // Allocate records spanning byte 0 (bits 0-7) and byte 1 (bits 8-15).
        allocate_io(&mut dev, &bm_val, 7).unwrap(); // byte 0, bit 7
        allocate_io(&mut dev, &bm_val, 8).unwrap(); // byte 1, bit 0
        assert!(is_allocated_io(&mut dev, &bm_val, 7).unwrap());
        assert!(is_allocated_io(&mut dev, &bm_val, 8).unwrap());
        assert!(!is_allocated_io(&mut dev, &bm_val, 6).unwrap());
        assert!(!is_allocated_io(&mut dev, &bm_val, 9).unwrap());
        free_io(&mut dev, &bm_val, 7).unwrap();
        assert!(!is_allocated_io(&mut dev, &bm_val, 7).unwrap());
        assert!(is_allocated_io(&mut dev, &bm_val, 8).unwrap());
    }

    // -------------------------------------------------------------------------
    // allocate_io / free_io — Resident layout, on a real formatted volume.
    // -------------------------------------------------------------------------

    /// The allocator contract every rollback site in `write.rs` depends on:
    /// after `allocate_io` succeeds, the paired `free_io` must succeed.
    #[test]
    fn resident_free_after_allocate_succeeds() {
        let (mut dev, bm_val) = resident_bm(&SYSTEM_RECORDS_IN_USE);
        assert!(
            matches!(bm_val.layout, MftBitmapLayout::Resident { .. }),
            "fixture must produce the Resident layout"
        );

        let rec = find_free_record_io(&mut dev, &bm_val, 24)
            .unwrap()
            .expect("volume must have a free MFT record");
        allocate_io(&mut dev, &bm_val, rec).unwrap();
        free_io(&mut dev, &bm_val, rec)
            .expect("free after allocate must succeed — every rollback site depends on it");
        assert!(
            !is_allocated_io(&mut dev, &bm_val, rec).unwrap(),
            "the freed bit must be clear on disk"
        );
    }

    /// The asymmetry itself: a resident write must be visible to the next
    /// resident read.
    #[test]
    fn resident_allocate_is_visible_to_the_next_read() {
        let (mut dev, bm_val) = resident_bm(&SYSTEM_RECORDS_IN_USE);

        allocate_io(&mut dev, &bm_val, 40).unwrap();
        assert!(
            is_allocated_io(&mut dev, &bm_val, 40).unwrap(),
            "allocate_io wrote the bit; is_allocated_io must see it"
        );
        assert_eq!(
            find_free_record_io(&mut dev, &bm_val, 40).unwrap(),
            Some(41),
            "the allocated record must no longer be handed out"
        );
    }

    /// `count_free_io` reads the same bitmap and must move with it.
    #[test]
    fn resident_count_free_reflects_allocation() {
        let (mut dev, bm_val) = resident_bm(&SYSTEM_RECORDS_IN_USE);

        let before = count_free_io(&mut dev, &bm_val).unwrap();
        assert_eq!(before, 64 - 24);
        allocate_io(&mut dev, &bm_val, 30).unwrap();
        assert_eq!(count_free_io(&mut dev, &bm_val).unwrap(), before - 1);
        free_io(&mut dev, &bm_val, 30).unwrap();
        assert_eq!(count_free_io(&mut dev, &bm_val).unwrap(), before);
    }

    /// A resident bitmap read must still refuse a byte past its value.
    #[test]
    fn resident_read_past_bitmap_length_errors() {
        let (mut dev, bm_val) = resident_bm(&SYSTEM_RECORDS_IN_USE);
        let err = read_bitmap_byte_io(&mut dev, &bm_val, 8).unwrap_err();
        assert!(err.contains("past resident bitmap length"), "{err}");
    }
}

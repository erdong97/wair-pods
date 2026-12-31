//! One slot per minute per pair, only from device notifications. Empty slots stay empty.
use std::{collections::{BTreeMap, HashMap}, fs, sync::{Mutex, OnceLock, mpsc}, time::{SystemTime, UNIX_EPOCH}};
use wair_core::{aap, device::{Battery, BatteryStatus, DeviceState}, settings::SettingsStore};

type Sample = [u8; 4];
type Book = BTreeMap<u64, Sample>;
const MISSING: u8 = 255;
static TX: OnceLock<mpsc::SyncSender<(u64, u64, Sample)>> = OnceLock::new();
static DATA: OnceLock<Mutex<HashMap<u64, Book>>> = OnceLock::new();

fn minute() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()/60 }

fn pack(b: Battery) -> u8 {
    b.percent.filter(|&v| v <= 100).map_or(MISSING, |v| v | if b.status == BatteryStatus::Charging { 128 } else { 0 })
}

pub fn record(address: u64, data: [Battery; 4]) {
    let row = data.map(pack);
    if row != [MISSING; 4] && let Some(tx) = TX.get() { let _ = tx.try_send((address, minute(), row)); }
}

pub fn packet(address: u64, frame: &[u8]) {
    if !frame.starts_with(&[4,0,4,0,4,0]) { return; }
    let mut st = DeviceState::new(Default::default(), Default::default(), Default::default());
    aap::apply(frame, &mut st, 0);
    record(address, [st.left_battery(), st.right_battery(), st.case_battery(), st.headphone_battery()]);
}

fn merge(book: &mut Book, now: u64, data: Sample) -> bool {
    let row = book.entry(now).or_insert([MISSING; 4]);
    let before = *row;
    for (v, new) in row.iter_mut().zip(data) {
        if new & 127 <= 100 { *v = new; }
    }
    let changed = before != *row;
    book.retain(|&time,_| time <= now && now-time < 1440);
    changed
}

fn encode(book: &Book) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(book.len()*12);
    for (time, row) in book {
        bytes.extend(time.to_le_bytes());
        bytes.extend(row);
    }
    bytes
}

fn decode(bytes: &[u8], now: u64) -> Book {
    let mut book = Book::new();
    for b in bytes.as_chunks::<12>().0 {
        let at = u64::from_le_bytes(b[..8].try_into().unwrap());
        if at <= now && now-at < 1440 { book.insert(at, b[8..].try_into().unwrap()); }
    }
    book
}

pub fn start() {
    let (tx, rx) = mpsc::sync_channel(64);
    if TX.set(tx).is_err() { return; }
    let data = DATA.get_or_init(Mutex::default);
    std::thread::spawn(move || {
        let folder = SettingsStore::default_dir().map(|p| p.join("Super-AirPods/battery")).filter(|d| fs::create_dir_all(d).is_ok());
        while let Ok((address, now, sample)) = rx.recv() {
            let path = folder.as_ref().map(|d| d.join(format!("{address:012x}.levels")));
            let mut all = data.lock().unwrap_or_else(|e| e.into_inner());
            let first = !all.contains_key(&address);
            let book = all.entry(address).or_insert_with(|| {
                path.as_ref().and_then(|f| fs::read(f).ok()).map(|b| decode(&b, now)).unwrap_or_default()
            });
            if !merge(book, now, sample) && !first { continue; }
            let bytes = encode(book);
            drop(all);
            if let Some(file) = path {
                let temp = file.with_extension("tmp");
                if let Err(e) = fs::write(&temp, bytes).and_then(|_| fs::rename(temp, file)) {
                    log::warn!("Saving battery history failed: {e}");
                }
            }
            if let Some(core) = crate::backend::get() { core.mark(); }
        }
    });
}

pub type Samples = [Option<(u8,bool)>; 60];

pub fn samples(address: u64, part: usize, width: u64) -> Samples {
    let Some(data) = DATA.get() else { return [None; 60] };
    let all = data.lock().unwrap_or_else(|e| e.into_inner());
    all.get(&address).map_or([None; 60], |book| aggregate(book, minute(), part, width))
}

fn aggregate(book: &Book, now: u64, part: usize, width: u64) -> Samples {
    let mut samples = [None; 60];
    for (&at, row) in book.range(now.saturating_sub(60*width-1)..=now) {
        let v = row[part];
        if v & 127 <= 100 { samples[59-((now-at)/width) as usize] = Some((v & 127, v & 128 != 0)); }
    }
    samples
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn chart_preserves_gaps_and_selects_the_latest_reading_for_each_part() {
        let mut book = Book::new();
        merge(&mut book, 1500, [91,255,255,255]);
        merge(&mut book, 1550, [86,80,255,255]);
        merge(&mut book, 1560, [85,255,128+60,255]);
        let hour = aggregate(&book,1560,0,1);
        assert_eq!(hour[49], Some((86,false)));
        assert_eq!(hour[50], None);
        assert_eq!(hour[59], Some((85,false)));
        assert_eq!(hour.iter().flatten().count(), 2);
        assert_eq!(aggregate(&book,1560,1,24)[59], Some((80,false)));
        assert_eq!(aggregate(&book,1560,2,24)[59], Some((60,true)));
        assert_eq!(aggregate(&book,1560,0,24)[57], Some((91,false)));
    }

    #[test]
    fn minute_merges_partial_reports_and_keeps_real_zero() {
        let mut book = Book::new();
        merge(&mut book, 1000, [0,255,255,255]);
        merge(&mut book, 1000, [255,85,128+54,255]);
        assert_eq!(book[&1000], [0,85,182,255]);
        assert!(!merge(&mut book, 1000, [0,85,255,255]));
        assert_eq!(decode(&encode(&book), 1000), book);
        assert!(decode(&encode(&book), 2440).is_empty());
        assert!(decode(&[0; 11], 0).is_empty());
    }
}

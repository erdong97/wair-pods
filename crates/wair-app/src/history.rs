//! Heart history belongs to the Windows user, independent of the temporary UI profile.
//! Only real, validated sensor frames enter the recorder. Demo values never reach it.
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use wair_core::settings::SettingsStore;
use wair_win::{dpapi, heart_window::local_stamp};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading {
    pub second: u32,
    pub bpm: u8,
}

#[derive(Clone, Default)]
pub struct Day {
    pub date: u32,
    /// Latest recorded measurement, independent of the date being browsed.
    pub latest: Option<(u32, Reading)>,
    pub previous: Option<u32>,
    pub next: Option<u32>,
    pub samples: Arc<Vec<Reading>>,
    pub failed: bool,
}

mod csv;
pub use csv::{backup_before_uninstall, transfer};

enum Message {
    Transfer(PathBuf, bool, mpsc::Sender<io::Result<usize>>),
    Add(u32, Reading),
    Load(u32),
    Flush(mpsc::Sender<()>),
}

static RECORDER: OnceLock<mpsc::Sender<Message>> = OnceLock::new();
static VIEW: OnceLock<Mutex<Day>> = OnceLock::new();

fn view() -> &'static Mutex<Day> { VIEW.get_or_init(Mutex::default) }

pub fn start() {
    let Some(root) = SettingsStore::default_dir() else { return };
    let dir = root.join("Super-AirPods").join("heart");
    let (send, recv) = mpsc::channel();
    if RECORDER.set(send).is_err() { return; }
    std::thread::spawn(move || {
        let mut book = Archive::open(dir);
        while let Ok(msg) = recv.recv() {
            match msg {
                Message::Flush(done) => { let _ = done.send(()); continue; }
                Message::Load(date) => book.load(date),
                Message::Transfer(path, save, reply) => {
                    let result = if save { book.export_csv(&path) } else { book.import_csv(&path) };
                    if !save {
                        book = Archive::open(book.dir.clone());
                        book.load(0);
                    }
                    let _ = reply.send(result);
                }
                Message::Add(date, sample) => book.add(date, sample),
            }
            if let Some(core) = crate::backend::get() { core.mark(); }
        }
    });
}

pub fn flush() {
    let (send, recv) = mpsc::channel();
    if RECORDER.get().is_some_and(|tx| tx.send(Message::Flush(send)).is_ok()) {
        let _ = recv.recv_timeout(std::time::Duration::from_secs(2));
    }
}

fn measurement(frame: &[u8]) -> Option<u8> {
    if !frame.starts_with(&[4, 0, 4, 0, 0x17, 0]) { return None; }
    wair_core::aap::parse_heart_rate(frame).map(|(bpm, _)| bpm)
}

pub fn record(frame: &[u8]) -> Option<u8> {
    let bpm = measurement(frame)?;
    if let Some(tx) = RECORDER.get() {
        let (date, second) = local_stamp();
        let _ = tx.send(Message::Add(date, Reading { second, bpm }));
    }
    Some(bpm)
}

/// Ask the worker for one day. Zero follows the latest available day.
pub fn day(date: u32) -> Option<Day> {
    let Some(tx) = RECORDER.get() else { return Some(Day::default()) };
    let mut d = view().lock().unwrap_or_else(|e| e.into_inner());
    if d.date == u32::MAX { return None; }
    if d.date == 0 || (date != 0 && date != d.date) || (date == 0 && d.next.is_some()) {
        if tx.send(Message::Load(date)).is_err() { return Some(Day { failed: true, ..Day::default() }); }
        d.date = u32::MAX;
        return None;
    }
    Some(d.clone())
}

struct Archive {
    dir: PathBuf,
    days: Vec<u32>,
    scan_failed: bool,
}

impl Archive {
    fn open(dir: PathBuf) -> Self {
        match Self::scan(&dir) {
            Ok(days) => Self { dir, days, scan_failed: false },
            Err(e) => {
                log::warn!("heart history scan failed: {}", e.kind());
                Self { dir, days: Vec::new(), scan_failed: true }
            }
        }
    }

    // No readings yet is normal. Other errors must not look like an empty
    // archive, especially when deciding whether to offer a backup on uninstall.
    fn scan(dir: &Path) -> io::Result<Vec<u32>> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut days = Vec::new();
        for e in entries {
            let p = e?.path();
            if p.extension().is_some_and(|s| s.eq_ignore_ascii_case("hr"))
                && let Some(stem) = p.file_stem().and_then(|s| s.to_str())
                && stem.len() == 8 && stem.bytes().all(|b| b.is_ascii_digit())
                && let Ok(date) = stem.parse()
            {
                days.push(date);
            }
        }
        days.sort_unstable();
        Ok(days)
    }

    fn file(&self, date: u32) -> PathBuf { self.dir.join(format!("{date:08}.hr")) }

    fn load(&self, date: u32) {
        let date = if date == 0 { self.days.last().copied().unwrap_or_else(|| local_stamp().0) } else { date };
        let mut d = Day { date, failed: self.scan_failed, ..Day::default() };
        self.neighbors(&mut d);
        if self.days.contains(&date) {
            match read(&self.file(date)) {
                Ok((samples, partial)) => { d.samples = Arc::new(samples); d.failed = partial; }
                Err(_) => d.failed = true,
            }
        }
        let mut current = view().lock().unwrap_or_else(|e| e.into_inner());
        d.latest = current.latest;
        if let Some(&last) = d.samples.last()
            && d.latest.is_none_or(|(day, r)| (date, last.second) >= (day, r.second))
        {
            d.latest = Some((date, last));
        }
        *current = d;
    }

    fn neighbors(&self, d: &mut Day) {
        d.previous = self.days.iter().rev().copied().find(|x| *x < d.date);
        d.next = self.days.iter().copied().find(|x| *x > d.date);
    }

    fn add(&mut self, date: u32, reading: Reading) {
        let result = append(&self.file(date), reading);
        let mut d = view().lock().unwrap_or_else(|e| e.into_inner());
        d.latest = Some((date, reading));
        if let Err(e) = result {
            log::warn!("heart history write failed: {}", e.kind());
            d.failed = true;
            return;
        }
        if let Err(i) = self.days.binary_search(&date) { self.days.insert(i, date); }
        self.neighbors(&mut d);
        if d.date == date {
            let samples = Arc::make_mut(&mut d.samples);
            let pos = samples.partition_point(|r| r.second <= reading.second);
            samples.insert(pos, reading);
        }
    }
}

fn encode(r: Reading) -> io::Result<String> {
    let mut bytes = r.second.to_le_bytes().to_vec();
    bytes.push(r.bpm);
    let encrypted = dpapi::protect(&bytes)?;
    // A leading delimiter isolates an interrupted write from the next sample.
    let mut line = String::from("\n");
    for b in encrypted {
        use std::fmt::Write;
        let _ = write!(line, "{b:02x}");
    }
    Ok(line)
}

fn append(path: &Path, r: Reading) -> io::Result<()> {
    if let Some(dir) = path.parent() { fs::create_dir_all(dir)?; }
    let line = encode(r)?;
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(line.as_bytes())?;
    file.sync_data()
}

fn decode(s: &str) -> Option<Reading> {
    if s.len() > 4096 || s.len()%2 != 0 || !s.is_ascii() { return None; }
    let bytes: Vec<_> = (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i+2],16)).collect::<Result<_,_>>().ok()?;
    let data = dpapi::unprotect(&bytes).ok()?;
    let &[a,b,c,d,bpm] = data.as_slice() else { return None };
    let second = u32::from_le_bytes([a,b,c,d]);
    (second < 86400 && (30..=220).contains(&bpm)).then_some(Reading { second, bpm })
}

fn read(path: &Path) -> io::Result<(Vec<Reading>, bool)> {
    let mut values = Vec::new();
    let mut partial = false;
    for line in BufReader::new(fs::File::open(path)?).lines() {
        let line = line?;
        if line.is_empty() { continue; }
        if let Some(sample) = decode(&line) { values.push(sample); } else { partial = true; }
    }
    values.sort_by_key(|r| r.second);
    Ok((values, partial))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_valid_sensor_packets_reach_history() {
        let mut frame = vec![4,0,4,0,0x17,0,0,0,16,0,26,0,16,1,34,22,8,84,26,18];
        let mut payload = [0;18];
        payload[1] = 75;
        payload[2] = 150;
        payload[15] = 0x20;
        frame.extend(payload);
        assert_eq!(measurement(&frame), Some(75));
        frame[22] = 32;
        assert_eq!(measurement(&frame), None);
        frame[22] = 150;
        frame[4] = 9;
        assert_eq!(measurement(&frame), None);
        assert_eq!(measurement(&[]), None);
    }

    #[test]
    fn first_reading_is_durable_and_equal_values_are_distinct() {
        let dir = std::env::temp_dir().join(format!("wair-history-{}-{:?}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let p = dir.join("20261228.hr");
        let one = Reading { second: 12345, bpm: 81 };
        append(&p, one).unwrap();
        assert_eq!(read(&p).unwrap(), (vec![one],false));
        OpenOptions::new().append(true).open(&p).unwrap().write_all(b"\npartial").unwrap();
        let two = Reading { second: 12346, bpm: 81 };
        append(&p, two).unwrap();
        assert_eq!(read(&p).unwrap(), (vec![one,two],true));
        let next = dir.join("20261229.hr");
        append(&next, Reading { second: 2, bpm: 79 }).unwrap();
        let restarted = Archive::open(dir.clone());
        assert_eq!(restarted.days, [20261228, 20261229]);
        restarted.load(0);
        let current = view().lock().unwrap().clone();
        assert_eq!(current.previous, Some(20261228));
        assert_eq!(current.samples[0].bpm, 79);
        restarted.load(20261228);
        let previous = view().lock().unwrap().clone();
        assert_eq!(previous.next, Some(20261229));
        assert_eq!(previous.samples.len(), 2);
        assert!(previous.failed);
        assert_eq!(previous.latest, Some((20261229, Reading { second: 2, bpm: 79 })));
        let fresh = Reading { second: 3, bpm: 77 };
        let mut restarted = restarted;
        restarted.add(20261229, fresh);
        let earlier = view().lock().unwrap().clone();
        assert_eq!(earlier.latest, Some((20261229, fresh)));
        assert_eq!(earlier.samples, previous.samples);
        fs::remove_file(next).unwrap();
        fs::remove_file(p).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}

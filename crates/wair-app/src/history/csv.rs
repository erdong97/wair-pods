//! Portable, local-time backups. Serialize transfers with sensor writes on the recorder.
use super::*;
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Seek, SeekFrom};
use crate::i18n::t;
use wair_win::heart_files;

const HEADER: &str = "Date,Time,BPM";
fn invalid() -> io::Error { io::Error::new(io::ErrorKind::InvalidData, "Invalid heart rate CSV") }

fn valid_date(y: u32, m: u32, d: u32) -> bool {
    let leap = y%4 == 0 && (y%100 != 0 || y%400 == 0);
    let days = match m { 2 if leap => 29, 2 => 28, 4|6|9|11 => 30, 1..=12 => 31, _ => 0 };
    y >= 1900 && d > 0 && d <= days
}

// A row including CRLF is at most 25 bytes. Bound the allocation even for
// unexpected binary files or a malformed CSV with no newline.
fn next_line(input: &mut impl BufRead, line: &mut String) -> io::Result<bool> {
    line.clear();
    let size = input.by_ref().take(26).read_line(line)?;
    if size > 25 { return Err(invalid()); }
    if line.ends_with('\n') {
        line.pop();
        if line.ends_with('\r') { line.pop(); }
    }
    Ok(size > 0)
}

fn parse(line: &str) -> io::Result<(u32, Reading)> {
    if !line.is_ascii() || !(22..=23).contains(&line.len()) { return Err(invalid()); }
    for (i, b) in line.bytes().enumerate() {
        let valid = match i { 4|7 => b == b'-', 10|19 => b == b',', 13|16 => b == b':', _ => b.is_ascii_digit() };
        if !valid { return Err(invalid()); }
    }
    let num = |s: &str| s.parse::<u32>().map_err(|_| invalid());
    let (y,m,d) = (num(&line[..4])?, num(&line[5..7])?, num(&line[8..10])?);
    let (h,min,s,bpm) = (num(&line[11..13])?,num(&line[14..16])?,num(&line[17..19])?,num(&line[20..])?);
    if !valid_date(y,m,d) || h >= 24 || min >= 60 || s >= 60 || !(30..=220).contains(&bpm) {
        return Err(invalid());
    }
    Ok((y*10000+m*100+d, Reading { second:h*3600+min*60+s, bpm:bpm as u8 }))
}

impl Archive {
    pub(super) fn export_csv(&self, path: &Path) -> io::Result<usize> {
        let parent = path.parent().ok_or_else(invalid)?.canonicalize()?;
        let profile = self.dir.parent().and_then(Path::parent).ok_or_else(invalid)?.canonicalize()?;
        let exe = std::env::current_exe()?.canonicalize()?;
        if parent.starts_with(&profile) || parent.starts_with(exe.parent().ok_or_else(invalid)?) {
            return Err(io::Error::other("Choose a folder outside the application and its data"));
        }
        let days = Self::scan(&self.dir)?;
        let today = local_stamp().0;
        if self.days.iter().any(|date| days.binary_search(date).is_err())
            || days.iter().any(|&d| d > today || !valid_date(d/10000, d/100%100, d%100))
        {
            return Err(invalid());
        }
        // Never truncate an existing backup on a partial read, cancellation or write error.
        let tmp = parent.join(format!(".wair-pods-{}.tmp", std::process::id()));
        let file = OpenOptions::new().create_new(true).write(true).open(&tmp)?;
        let result = (|| {
            let mut out = io::BufWriter::new(file);
            writeln!(out,"{HEADER}")?;
            let mut count = 0;
            for date in days {
                let (data,partial) = read(&self.file(date))?;
                if partial { return Err(invalid()); }
                for r in data {
                    let v = r.second;
                    writeln!(out,"{:04}-{:02}-{:02},{:02}:{:02}:{:02},{}",date/10000,date/100%100,date%100,v/3600,v/60%60,v%60,r.bpm)?;
                    count += 1;
                }
            }
            if count == 0 { return Err(invalid()); }
            out.flush()?;
            out.get_ref().sync_all()?;
            drop(out);
            fs::rename(&tmp, path)?;
            Ok(count)
        })();
        if result.is_err() { let _ = fs::remove_file(&tmp); }
        result
    }

    pub(super) fn import_csv(&self, path: &Path) -> io::Result<usize> {
        let mut input = BufReader::new(fs::File::open(path)?);
        let mut line = String::with_capacity(26);
        if !next_line(&mut input, &mut line)? || line.trim_start_matches('\u{feff}') != HEADER { return Err(invalid()); }
        let mut days: BTreeMap<u32, Vec<Reading>> = BTreeMap::new();
        let today = local_stamp().0;
        while next_line(&mut input, &mut line)? {
            if line.is_empty() { continue; }
            let (date, r) = parse(&line)?;
            if date > today { return Err(invalid()); }
            days.entry(date).or_default().push(r);
        }
        if days.is_empty() { return Err(invalid()); }
        fs::create_dir_all(&self.dir)?;
        // Validate every affected local day before appending anything. Keep only
        // unmatched readings in memory, not an encrypted copy of the whole archive.
        for (&date, data) in &mut days {
            let file = self.file(date);
            let mut existing = HashMap::<(u32,u8),usize>::new();
            if file.try_exists()? {
                let (old,partial) = read(&file)?;
                if partial { return Err(invalid()); }
                for r in old { *existing.entry((r.second,r.bpm)).or_default() += 1; }
            }
            // A sensor can legitimately emit two equal measurements in the same second.
            data.retain(|r| {
                let Some(n) = existing.get_mut(&(r.second, r.bpm)) else { return true };
                if *n == 0 { return true; }
                *n -= 1;
                false
            });
        }
        // Import runs on the recorder thread. Keep exclusive write access to
        // each changed day until all writes succeed, so an error on a later day
        // can be rolled back without truncating another writer's measurements.
        use std::os::windows::fs::OpenOptionsExt;
        let mut targets = Vec::new();
        let result = (|| {
            let mut count = 0;
            for (date, data) in days {
                if data.is_empty() { continue; }
                let path = self.file(date);
                let new = !path.try_exists()?;
                let mut file = OpenOptions::new().write(true).share_mode(1) // FILE_SHARE_READ
                    .create_new(new).open(&path)?;
                let original = if new { None } else { Some(file.seek(SeekFrom::End(0))?) };
                targets.push((path, file, original));
                let mut out = io::BufWriter::new(&targets.last().unwrap().1);
                for r in data {
                    out.write_all(encode(r)?.as_bytes())?;
                    count += 1;
                }
                out.flush()?;
                out.get_ref().sync_data()?;
            }
            Ok(count)
        })();
        if result.is_err() {
            for (path, file, original) in targets {
                let undo = match original {
                    Some(n) => file.set_len(n).and_then(|_| file.sync_data()),
                    None => { drop(file); fs::remove_file(path) }
                };
                if let Err(e) = undo { log::warn!("heart import rollback failed: {}", e.kind()); }
            }
        }
        result
    }
}

pub fn transfer(save: bool) -> io::Result<Option<mpsc::Receiver<io::Result<usize>>>> {
    let Some(path) = heart_files::pick(save, &t(if save {"csv.export"} else {"csv.import"}))? else { return Ok(None) };
    let (tx,rx) = mpsc::channel();
    RECORDER.get().ok_or_else(invalid)?.send(Message::Transfer(path,save,tx)).map_err(|_| invalid())?;
    Ok(Some(rx))
}

pub fn backup_before_uninstall() -> bool {
    let Some(root) = SettingsStore::default_dir() else {
        heart_files::error(&t("history.failed"));
        return false;
    };
    let book = Archive::open(root.join("Super-AirPods").join("heart"));
    if !book.scan_failed && book.days.is_empty() { return true; }
    match heart_files::ask_backup(&t("csv.ask")) {
        None => false,
        Some(false) => true,
        Some(true) => {
            let result = if RECORDER.get().is_some() {
                transfer(true).and_then(|rx| match rx {
                    None => Ok(None),
                    Some(rx) => rx.recv().map_err(|_| invalid())?.map(Some),
                })
            } else {
                heart_files::pick(true,&t("csv.export")).and_then(|p| p.map(|p| book.export_csv(&p)).transpose())
            };
            match result {
                Ok(Some(_)) => true,
                Ok(None) => false,
                Err(_) => { heart_files::error(&t("csv.error")); false }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sandbox(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("super-csv-{label}-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()))
    }

    #[test]
    fn missing_history_and_unreadable_history_are_distinct() {
        let root = sandbox("not-a-directory");
        let missing = Archive::open(root.clone());
        assert!(!missing.scan_failed && missing.days.is_empty());
        fs::write(&root, "file in place of a folder").unwrap();
        let unreadable = Archive::open(root.clone());
        fs::remove_file(root).unwrap();
        assert!(unreadable.scan_failed);
    }

    #[test]
    fn csv_line_bound_accepts_crlf_and_stops_before_reading_an_oversized_row() {
        let mut line = String::new();
        let mut input = &b"2024-01-01,23:59:59,220\r\n"[..];
        assert!(next_line(&mut input, &mut line).unwrap());
        assert_eq!(parse(&line).unwrap().1.bpm, 220);
        let data = [b'a'; 4096];
        let mut input = &data[..];
        assert!(next_line(&mut input, &mut line).is_err());
        assert_eq!(data.len() - input.len(), 26);
    }

    #[test]
    fn export_uses_the_whole_current_archive_including_mixed_case_extensions() {
        let root = sandbox("scan");
        let dir = root.join("profile/app/heart");
        let sample = Reading { second: 45, bpm: 78 };
        append(&dir.join("20240201.hr"), sample).unwrap();
        let book = Archive::open(dir.clone());
        append(&dir.join("20240202.HR"), sample).unwrap();
        let backup = root.join("backup.csv");
        let count = book.export_csv(&backup).unwrap();
        let exported = fs::read_to_string(backup).unwrap();
        fs::remove_dir_all(root).unwrap();
        assert_eq!(count, 2);
        assert!(exported.contains("2024-02-02,00:00:45,78"));
    }

    #[test]
    fn a_bad_calendar_day_cannot_replace_an_importable_backup() {
        let root = sandbox("bad-day");
        let dir = root.join("profile/app/heart");
        let sample = Reading { second: 45, bpm: 78 };
        for file in ["20240229.hr", "20240230.hr"] { append(&dir.join(file), sample).unwrap(); }
        let backup = root.join("backup.csv");
        fs::write(&backup, "original").unwrap();
        let result = Archive::open(dir).export_csv(&backup);
        let contents = fs::read_to_string(backup).unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(result.is_err());
        assert_eq!(contents, "original");
    }

    #[test]
    fn a_locked_later_day_does_not_change_earlier_days() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = sandbox("locked");
        let book = Archive::open(root.join("profile/app/heart"));
        let sample = Reading { second: 45, bpm: 78 };
        for date in [20240201, 20240203] { append(&book.file(date), sample).unwrap(); }
        let backup = root.join("backup.csv");
        fs::write(&backup, "Date,Time,BPM\n2024-02-01,00:00:00,75\n2024-02-02,00:00:01,80\n2024-02-03,00:00:02,81\n").unwrap();
        let lock = OpenOptions::new().read(true).share_mode(1).open(book.file(20240203)).unwrap();
        let result = book.import_csv(&backup);
        drop(lock);
        let first = read(&book.file(20240201)).unwrap().0;
        let created = book.file(20240202).exists();
        fs::remove_dir_all(root).unwrap();
        assert!(result.is_err());
        assert_eq!(first, [sample]);
        assert!(!created);
    }

    #[test]
    fn corrupt_later_day_does_not_leave_a_partial_import_or_replace_a_backup() {
        let root = std::env::temp_dir().join(format!("super-csv-corrupt-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let dir = root.join("profile/app/heart");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("20240202.hr"), "incomplete").unwrap();
        let dest = Archive::open(dir);
        let csv = root.join("backup.csv");
        let original = "Date,Time,BPM\n2024-02-01,00:00:00,75\n2024-02-02,00:00:01,80\n";
        fs::write(&csv, original).unwrap();
        assert!(dest.export_csv(&csv).is_err());
        assert_eq!(fs::read_to_string(&csv).unwrap(), original);
        assert!(dest.import_csv(&csv).is_err());
        let partial = dest.file(20240201).exists();
        fs::remove_dir_all(root).unwrap();
        assert!(!partial);
    }

    #[test]
    fn csv_round_trip_keeps_duplicates_and_rejects_invalid_rows_before_writing() {
        let dir = std::env::temp_dir().join(format!("super-csv-{}-{}",std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let source = Archive::open(dir.join("source/app/heart"));
        let dest = Archive::open(dir.join("dest/app/heart"));
        let sample = Reading { second: 45296, bpm: 75 };
        for _ in 0..2 { append(&source.file(20240229), sample).unwrap(); }
        append(&source.file(20240301), Reading {second: 2, bpm: 101}).unwrap();
        let csv = dir.join("backup.csv");
        let source = Archive::open(source.dir);
        assert_eq!(source.export_csv(&csv).unwrap(), 3);
        assert!(source.export_csv(&source.dir.join("unsafe.csv")).is_err());
        assert_eq!(dest.import_csv(&csv).unwrap(), 3);
        assert_eq!(dest.import_csv(&csv).unwrap(), 0);
        assert_eq!(read(&dest.file(20240229)).unwrap().0, [sample,sample]);
        fs::write(&csv, "Date,Time,BPM\n2024-01-01,11:12:13,75\n2023-02-29,12:01:01,74\n").unwrap();
        assert!(dest.import_csv(&csv).is_err());
        assert!(!dest.file(20240101).exists());
        assert!(parse("2024-01-01,24:00:00,80").is_err());
        assert!(parse("2024-01-01,01:00:00,221").is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}

use std::ffi::{CStr, OsStr};
use std::fs::File;
use std::io::Read;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Stdio};

pub(super) const EPOCH_MAX: u64 = 253_402_300_799;

pub(super) fn router_time(root: &Path, epoch: u64, format: &CStr) -> Option<String> {
    let mut timezone = String::new();
    if File::open(root.join("etc/TZ"))
        .and_then(|file| file.take(129).read_to_string(&mut timezone))
        .is_err()
        || timezone.len() > 128
        || timezone.trim().is_empty()
        || !timezone.trim().bytes().all(|byte| byte.is_ascii_graphic())
    {
        return local_time(epoch, format);
    }
    let (flag, value) = if cfg!(target_os = "macos") {
        ("-r", epoch.to_string())
    } else {
        ("-d", format!("@{epoch}"))
    };
    let mut date_format = vec![b'+'];
    date_format.extend_from_slice(format.to_bytes());
    let result = Command::new("/bin/date")
        .args([flag, &value])
        .arg(OsStr::from_bytes(&date_format))
        .env("TZ", timezone.trim())
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !result.status.success() {
        return None;
    }
    Some(String::from_utf8(result.stdout).ok()?.trim_end().to_owned())
}

/// Seconds east of UTC in the router's time zone at `epoch`.
pub(super) fn utc_offset(root: &Path, epoch: u64) -> Option<i64> {
    parse_offset(&router_time(root, epoch, c"%z")?)
}

fn parse_offset(text: &str) -> Option<i64> {
    let sign = match text.get(..1)? {
        "+" => 1,
        "-" => -1,
        _ => return None,
    };
    let digits = text.get(1..)?;
    if digits.len() != 4 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let hours: i64 = digits[..2].parse().ok()?;
    let minutes: i64 = digits[2..].parse().ok()?;
    (hours <= 23 && minutes <= 59).then_some(sign * (hours * 3600 + minutes * 60))
}

pub(crate) fn local_time(epoch: u64, format: &CStr) -> Option<String> {
    let seconds = epoch.try_into().ok()?;
    let mut date = MaybeUninit::<libc::tm>::uninit();
    let mut text = [0_u8; 48];
    // localtime_r initializes the caller-owned tm on success. strftime writes
    // at most text.len() bytes and reports how many bytes precede the NUL.
    let len = unsafe {
        if libc::localtime_r(&seconds, date.as_mut_ptr()).is_null() {
            return None;
        }
        libc::strftime(
            text.as_mut_ptr().cast(),
            text.len(),
            format.as_ptr(),
            date.as_ptr(),
        )
    };
    (len > 0)
        .then(|| std::str::from_utf8(&text[..len]).ok().map(str::to_owned))
        .flatten()
}

pub(super) fn parse_timestamp(timestamp: &str) -> Option<u64> {
    let fields = timestamp.as_bytes();
    fn number(bytes: &[u8]) -> Option<u64> {
        if bytes.iter().all(u8::is_ascii_digit) {
            std::str::from_utf8(bytes).ok()?.parse().ok()
        } else {
            None
        }
    }
    let year = number(fields.get(..4)?)?;
    if !(1970..=9999).contains(&year)
        || fields.get(4) != Some(&b'-')
        || fields.get(7) != Some(&b'-')
        || fields.get(10) != Some(&b'T')
        || fields.get(13) != Some(&b':')
        || fields.get(16) != Some(&b':')
    {
        return None;
    }
    let month = number(fields.get(5..7)?)?;
    let day = number(fields.get(8..10)?)?;
    let hour = number(fields.get(11..13)?)?;
    let minute = number(fields.get(14..16)?)?;
    let second = number(fields.get(17..19)?)?;
    let month_days = [
        31,
        if leap(year) { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if !(1..=12).contains(&month)
        || !(1..=month_days[month as usize - 1]).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let mut suffix = fields.get(19..)?;
    if let Some(fractional) = suffix.strip_prefix(b".") {
        let digits = fractional
            .iter()
            .take_while(|value| value.is_ascii_digit())
            .count();
        if digits == 0 {
            return None;
        }
        suffix = &fractional[digits..];
    }
    let days = days_until(year) - days_until(1970)
        + month_days[..month as usize - 1].iter().sum::<u64>()
        + day
        - 1;
    let epoch = days * 86400 + hour * 3600 + minute * 60 + second;
    let adjusted = match suffix {
        b"Z" => epoch,
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] => {
            let hours = number(&[*h1, *h2])?;
            let minutes = number(&[*m1, *m2])?;
            if hours > 23 || minutes > 59 {
                return None;
            }
            let offset = hours * 3600 + minutes * 60;
            if *sign == b'+' {
                epoch.checked_sub(offset)?
            } else {
                epoch.checked_add(offset)?
            }
        }
        _ => return None,
    };
    (0 < adjusted && adjusted <= EPOCH_MAX).then_some(adjusted)
}

pub(super) fn parse_saved_timestamp(text: &str) -> Option<u64> {
    let date = text.get(..10)?;
    let clock = text.get(11..19)?;
    if !matches!(text.as_bytes().get(10), Some(b'T' | b' ')) {
        return None;
    }
    let offset = text.get(19..)?.trim_start();
    if matches!(offset.as_bytes(), [b'+' | b'-', _, _, _, _]) {
        parse_timestamp(&format!(
            "{date}T{clock}{}:{}",
            offset.get(..3)?,
            offset.get(3..)?
        ))
    } else {
        parse_timestamp(&format!("{date}T{clock}{offset}"))
    }
}

fn leap(year: u64) -> bool {
    year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
}

fn days_until(year: u64) -> u64 {
    let preceding = year - 1;
    preceding * 365 + preceding / 4 - preceding / 100 + preceding / 400
}

#[cfg(test)]
mod tests {
    use super::parse_offset;

    #[test]
    fn zone_offsets_parse_from_strftime_text() {
        assert_eq!(parse_offset("+0800"), Some(8 * 3600));
        assert_eq!(parse_offset("-0330"), Some(-(3 * 3600 + 30 * 60)));
        assert_eq!(parse_offset("+0000"), Some(0));
        for bad in ["0800", "+08:00", "+2400", "+0860", "", "+08", "CST"] {
            assert_eq!(parse_offset(bad), None, "{bad}");
        }
    }
}

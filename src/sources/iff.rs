//! Parser for the Dutch rail timetable in IFF format (NS and other train
//! operators), as published in `ns-latest.zip` on the NDOV loket.
//!
//! The archive holds a set of `.dat` files with comma separated, fixed width
//! records and CRLF line endings, encoded as Windows-1252. The first line of
//! each file is a header (`@100,<from>,<to>,...`) holding the validity period
//! as `DDMMYYYY`.
//!
//! - `timetbls.dat` / `timetbls_new.dat`: the services. The `_new` file is
//!   identical except that it carries extra `?` platform records (the `9x`
//!   platforms of replacement buses), so it is preferred when present.
//! - `footnote.dat`: per footnote id a string of `0`/`1`, one character per
//!   day starting at the validity start. A service runs on the days of its `-`
//!   record.
//! - `stations.dat`: coordinates are Dutch RD in units of 10 m (`013601` is
//!   x = 136.01 km), also for foreign stations; `000000` means unknown.
//!
//! Stop indices in `%`, `&` and `*` records count only real stops (not passing
//! points), 1-based and inclusive. They are converted to ranges of indices in
//! [`Service::calls`], which includes passing points.

use std::collections::HashMap;
use std::io::{Read, Seek};
use std::ops::Range;

use jiff::civil::Date;

use crate::{
    geo::{LatLon, Rd},
    sources::days::{DateRange, DaySet, DaySetId, DaySets},
};

#[derive(Debug)]
pub struct ParseError(pub String);

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "IFF: {}", self.0)
    }
}

impl std::error::Error for ParseError {}

#[derive(Debug, Clone, PartialEq)]
pub struct Company {
    pub id: u32,
    pub code: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Station {
    /// Short code such as `ut`.
    pub code: String,
    pub name: String,
    /// Country code such as `NL` or `D`.
    pub country: String,
    /// WGS84 `(latitude, longitude)`, when the station has coordinates.
    pub position: Option<LatLon>,
    pub dutch: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TransportMode {
    pub code: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub station: String,
    /// Seconds since the start of the service day; may exceed 86400.
    pub arrival: Option<u32>,
    pub departure: Option<u32>,
    pub arrival_track: Option<String>,
    pub departure_track: Option<String>,
    /// A passing point: the train does not stop, and there are no times or
    /// tracks.
    pub passing: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Service {
    pub id: u32,
    pub company: u32,
    /// The days the service runs, in [`IffTimetable::day_sets`].
    pub days: DaySetId,
    /// Stops and passing points in order.
    pub calls: Vec<Call>,
    /// All ranges index into `calls` (passing points included). Ranges of
    /// consecutive train numbers overlap on the call where the number changes.
    pub train_numbers: Vec<(u32, Range<usize>)>,
    pub modes: Vec<(String, Range<usize>)>,
    pub attributes: Vec<(String, Range<usize>)>,
}

#[derive(Debug, Clone)]
pub struct IffTimetable {
    /// The days the timetable is valid for.
    pub validity: DateRange,
    /// The distinct sets of days services refer to, one per footnote.
    pub day_sets: DaySets,
    pub companies: Vec<Company>,
    pub stations: Vec<Station>,
    pub transport_modes: Vec<TransportMode>,
    pub services: Vec<Service>,
}

fn err(msg: impl Into<String>) -> ParseError {
    ParseError(msg.into())
}

/// Decodes Windows-1252 bytes.
fn decode(bytes: &[u8]) -> String {
    const HIGH: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž',
        '\u{8f}', '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}',
        'ž', 'Ÿ',
    ];
    if bytes.is_ascii() {
        // Safe: ASCII is valid UTF-8.
        return String::from_utf8_lossy(bytes).into_owned();
    }
    bytes
        .iter()
        .map(|&b| match b {
            0x80..=0x9f => HIGH[usize::from(b - 0x80)],
            _ => char::from(b),
        })
        .collect()
}

fn lines(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    data.split(|&b| b == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
        .filter(|l| !l.is_empty())
}

fn trim(field: &[u8]) -> &[u8] {
    let start = field.iter().position(|b| *b != b' ').unwrap_or(field.len());
    let end = field
        .iter()
        .rposition(|b| *b != b' ')
        .map_or(start, |p| p + 1);
    &field[start..end]
}

fn text(field: &[u8]) -> String {
    decode(trim(field))
}

fn num(field: &[u8]) -> Option<u32> {
    std::str::from_utf8(trim(field)).ok()?.parse().ok()
}

fn time(field: &[u8]) -> Option<u32> {
    let f = trim(field);
    if f.len() != 4 {
        return None;
    }
    let v = num(f)?;
    let (h, m) = (v / 100, v % 100);
    (m < 60).then_some(h * 3600 + m * 60)
}

fn date(field: &[u8]) -> Option<Date> {
    let f = trim(field);
    if f.len() != 8 {
        return None;
    }
    let v = num(f)?;
    Date::new(
        (v % 10000) as i16,
        (v / 10000 % 100) as i8,
        (v / 1_000_000) as i8,
    )
    .ok()
}

fn read_file(
    zip: &mut zip::ZipArchive<impl Read + Seek>,
    name: &str,
) -> Result<Option<Vec<u8>>, ParseError> {
    let found = zip
        .file_names()
        .find(|n| {
            n.rsplit('/')
                .next()
                .is_some_and(|b| b.eq_ignore_ascii_case(name))
        })
        .map(str::to_owned);
    let Some(found) = found else { return Ok(None) };
    let mut file = zip
        .by_name(&found)
        .map_err(|e| err(format!("{name}: {e}")))?;
    let mut data = Vec::with_capacity(usize::try_from(file.size()).unwrap_or(0));
    file.read_to_end(&mut data)
        .map_err(|e| err(format!("{name}: {e}")))?;
    Ok(Some(data))
}

fn require(zip: &mut zip::ZipArchive<impl Read + Seek>, name: &str) -> Result<Vec<u8>, ParseError> {
    read_file(zip, name)?.ok_or_else(|| err(format!("{name} missing from archive")))
}

fn fields(line: &[u8]) -> Vec<&[u8]> {
    line.split(|&b| b == b',').collect()
}

fn parse_delivery(data: &[u8]) -> Result<DateRange, ParseError> {
    let first = lines(data)
        .next()
        .ok_or_else(|| err("empty delivery.dat"))?;
    let f = fields(first);
    let from = f.get(1).and_then(|v| date(v));
    let to = f.get(2).and_then(|v| date(v));
    from.zip(to)
        .map(|(from, to)| DateRange::new(from, to))
        .ok_or_else(|| err("delivery.dat has no validity period"))
}

fn parse_companies(data: &[u8]) -> Vec<Company> {
    let mut out = Vec::new();
    for line in lines(data).filter(|l| l[0] != b'@') {
        let f = fields(line);
        match (f.first().and_then(|v| num(v)), f.get(1), f.get(2)) {
            (Some(id), Some(code), Some(name)) => out.push(Company {
                id,
                code: text(code),
                name: text(name),
            }),
            _ => tracing::debug!("IFF: malformed company record"),
        }
    }
    out
}

fn parse_modes(data: &[u8]) -> Vec<TransportMode> {
    let mut out = Vec::new();
    for line in lines(data).filter(|l| l[0] != b'@') {
        let f = fields(line);
        if f.len() >= 2 {
            out.push(TransportMode {
                code: text(f[0]),
                description: text(f[1]),
            });
        } else {
            tracing::debug!("IFF: malformed transport mode record");
        }
    }
    out
}

fn parse_stations(data: &[u8]) -> Vec<Station> {
    let mut out = Vec::new();
    for line in lines(data).filter(|l| l[0] != b'@') {
        let f: Vec<&[u8]> = line.splitn(10, |&b| b == b',').collect();
        if f.len() < 10 {
            tracing::debug!("IFF: malformed station record");
            continue;
        }
        let position = match (num(f[7]), num(f[8])) {
            (Some(x), Some(y)) if x != 0 || y != 0 => {
                Some(Rd::new(f64::from(x) * 10.0, f64::from(y) * 10.0).to_wgs84())
            }
            _ => None,
        };
        out.push(Station {
            code: text(f[1]),
            name: text(f[9]),
            country: text(f[4]),
            position,
            dutch: trim(f[0]) == b"1",
        });
    }
    out
}

/// The days of each footnote, stored once per distinct set.
#[derive(Default)]
struct Footnotes {
    by_id: HashMap<u32, DaySetId>,
    day_sets: DaySets,
}

impl Footnotes {
    fn parse(data: &[u8], from: Date) -> Self {
        let mut footnotes = Self::default();
        let mut current = None;
        for line in lines(data) {
            match line[0] {
                b'@' => {}
                b'#' => current = num(&line[1..]),
                _ => {
                    let Some(id) = current.take() else { continue };
                    let days = footnotes.day_sets.intern(DaySet::from_bits(from, line));
                    footnotes.by_id.insert(id, days);
                }
            }
        }
        footnotes
    }

    /// The days of `footnote`; no days at all for a missing or unknown one.
    fn days(&mut self, service: u32, footnote: Option<u32>) -> DaySetId {
        match footnote.and_then(|footnote| self.by_id.get(&footnote)) {
            Some(&days) => days,
            None => {
                tracing::debug!(service, "IFF: service without known footnote");
                self.day_sets.intern(DaySet::default())
            }
        }
    }
}

/// A service being assembled; ranges are still in stop numbers.
#[derive(Default)]
struct Pending {
    id: u32,
    company: u32,
    footnote: Option<u32>,
    calls: Vec<Call>,
    /// Index in `calls` of each stop (passing points excluded).
    stops: Vec<usize>,
    numbers: Vec<(u32, u32, u32)>,
    modes: Vec<(String, u32, u32)>,
    attributes: Vec<(String, u32, u32)>,
    tracks_set: bool,
}

impl Pending {
    /// Converts 1-based inclusive stop numbers to a range of call indices.
    fn range(&self, first: u32, last: u32) -> Option<Range<usize>> {
        let (first, last) = (first as usize, last as usize);
        if first == 0 || first > last || last > self.stops.len() {
            return None;
        }
        let start = if first == 1 { 0 } else { self.stops[first - 1] };
        let end = if last == self.stops.len() {
            self.calls.len()
        } else {
            self.stops[last - 1] + 1
        };
        Some(start..end)
    }

    fn finish(self, footnotes: &mut Footnotes) -> Option<Service> {
        if self.stops.is_empty() {
            tracing::debug!(service = self.id, "IFF: service without stops");
            return None;
        }
        let days = footnotes.days(self.id, self.footnote);
        let conv = |items: &[(u32, u32, u32)]| -> Vec<(u32, Range<usize>)> {
            items
                .iter()
                .filter_map(|&(v, a, b)| {
                    let r = self.range(a, b);
                    if r.is_none() {
                        tracing::debug!(service = self.id, "IFF: bad stop range");
                    }
                    r.map(|r| (v, r))
                })
                .collect()
        };
        let train_numbers = conv(&self.numbers);
        let modes = self
            .modes
            .iter()
            .filter_map(|(m, a, b)| self.range(*a, *b).map(|r| (m.clone(), r)))
            .collect();
        let attributes = self
            .attributes
            .iter()
            .filter_map(|(m, a, b)| self.range(*a, *b).map(|r| (m.clone(), r)))
            .collect();
        Some(Service {
            id: self.id,
            company: self.company,
            days,
            calls: self.calls,
            train_numbers,
            modes,
            attributes,
        })
    }
}

fn parse_services(data: &[u8], footnotes: &mut Footnotes) -> Vec<Service> {
    let mut services = Vec::new();
    let mut cur: Option<Pending> = None;
    for line in lines(data) {
        let body = &line[1..];
        let kind = line[0];
        if kind == b'#' {
            if let Some(p) = cur.take() {
                services.extend(p.finish(footnotes));
            }
            match num(body) {
                Some(id) => {
                    cur = Some(Pending {
                        id,
                        ..Pending::default()
                    })
                }
                None => tracing::debug!("IFF: malformed service id"),
            }
            continue;
        }
        let Some(p) = cur.as_mut() else { continue };
        let f = fields(body);
        let ok = match kind {
            b'%' if f.len() >= 5 => match (num(f[0]), num(f[1]), num(f[3]), num(f[4])) {
                (Some(c), Some(n), Some(a), Some(b)) => {
                    p.company = c;
                    p.numbers.push((n, a, b));
                    true
                }
                _ => false,
            },
            b'-' if !f.is_empty() => num(f[0]).map(|n| p.footnote = Some(n)).is_some(),
            b'&' | b'*' if f.len() >= 3 => match (num(f[1]), num(f[2])) {
                (Some(a), Some(b)) => {
                    let item = (text(f[0]), a, b);
                    if kind == b'&' {
                        p.modes.push(item);
                    } else {
                        p.attributes.push(item);
                    }
                    true
                }
                _ => false,
            },
            b'>' | b'.' | b'+' | b'<' if f.len() >= 2 => {
                let (arrival, departure) = match kind {
                    b'>' => (None, time(f[1])),
                    b'<' => (time(f[1]), None),
                    b'.' => (time(f[1]), time(f[1])),
                    _ => (time(f[1]), f.get(2).and_then(|v| time(v))),
                };
                let valid = match kind {
                    b'>' => departure.is_some(),
                    b'<' => arrival.is_some(),
                    b'.' => arrival.is_some(),
                    _ => arrival.is_some() && departure.is_some(),
                };
                if valid {
                    p.stops.push(p.calls.len());
                    p.calls.push(Call {
                        station: text(f[0]),
                        arrival,
                        departure,
                        arrival_track: None,
                        departure_track: None,
                        passing: false,
                    });
                    p.tracks_set = false;
                }
                valid
            }
            b';' if !f.is_empty() => {
                p.calls.push(Call {
                    station: text(f[0]),
                    arrival: None,
                    departure: None,
                    arrival_track: None,
                    departure_track: None,
                    passing: true,
                });
                p.tracks_set = true;
                true
            }
            b'?' if f.len() >= 2 => {
                // Several `?` records can follow a stop, each for other days;
                // only the first is used.
                if !p.tracks_set {
                    if let Some(call) = p.calls.last_mut() {
                        let (a, d) = (text(f[0]), text(f[1]));
                        call.arrival_track = (call.arrival.is_some() && !a.is_empty()).then_some(a);
                        call.departure_track =
                            (call.departure.is_some() && !d.is_empty()).then_some(d);
                    }
                    p.tracks_set = true;
                }
                true
            }
            b'@' => true,
            _ => false,
        };
        if !ok {
            tracing::debug!(service = p.id, "IFF: skipping malformed record");
        }
    }
    if let Some(p) = cur {
        services.extend(p.finish(footnotes));
    }
    services
}

/// Parses an IFF zip archive.
pub fn parse(archive: impl Read + Seek) -> Result<IffTimetable, ParseError> {
    let mut zip = zip::ZipArchive::new(archive).map_err(|e| err(e.to_string()))?;
    let validity = parse_delivery(&require(&mut zip, "delivery.dat")?)?;
    let companies = parse_companies(&require(&mut zip, "company.dat")?);
    let stations = parse_stations(&require(&mut zip, "stations.dat")?);
    let transport_modes = parse_modes(&require(&mut zip, "trnsmode.dat")?);
    let mut footnotes = Footnotes::parse(&require(&mut zip, "footnote.dat")?, validity.first);
    let timetable = match read_file(&mut zip, "timetbls_new.dat")? {
        Some(d) => d,
        None => require(&mut zip, "timetbls.dat")?,
    };
    let services = parse_services(&timetable, &mut footnotes);
    Ok(IffTimetable {
        validity,
        day_sets: footnotes.day_sets,
        companies,
        stations,
        transport_modes,
        services,
    })
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};

    use super::*;

    macro_rules! fixture {
        ($name:literal) => {
            (
                $name,
                &include_bytes!(concat!("../../tests/fixtures/sources/iff/", $name))[..],
            )
        };
    }

    fn archive(timetable_name: &str) -> Cursor<Vec<u8>> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default();
        let files = [
            fixture!("delivery.dat"),
            fixture!("company.dat"),
            fixture!("stations.dat"),
            fixture!("trnsmode.dat"),
            fixture!("footnote.dat"),
            fixture!("timetbls.dat"),
        ];
        for (name, data) in files {
            let name = if name == "timetbls.dat" {
                timetable_name
            } else {
                name
            };
            writer.start_file(name, opts).unwrap();
            writer.write_all(data).unwrap();
        }
        let mut c = writer.finish().unwrap();
        c.set_position(0);
        c
    }

    fn d(y: i16, m: i8, day: i8) -> Date {
        Date::new(y, m, day).unwrap()
    }

    #[test]
    fn metadata() {
        let t = parse(archive("timetbls.dat")).unwrap();
        assert_eq!(t.validity, DateRange::new(d(2027, 1, 1), d(2027, 1, 10)));
        assert_eq!(t.companies[0].id, 100);
        assert_eq!(t.companies[0].code, "NS");
        assert_eq!(t.transport_modes[0].code, "IC");
        let ut = t.stations.iter().find(|s| s.code == "ut").unwrap();
        assert!(ut.dutch);
        let LatLon { lat, lon } = ut.position.unwrap();
        assert!((lat - 52.09).abs() < 0.01 && (lon - 5.11).abs() < 0.01);
        let lg = t.stations.iter().find(|s| s.code == "lg").unwrap();
        assert_eq!(lg.name, "Liège-Guillemins");
        assert!(!lg.dutch && lg.position.is_none());
    }

    #[test]
    fn normal_service_with_passing_points_and_tracks() {
        let t = parse(archive("timetbls_new.dat")).unwrap();
        let s = t.services.iter().find(|s| s.id == 1).unwrap();
        assert_eq!(s.company, 100);
        assert_eq!(t.day_sets[s.days].len(), 10);
        assert_eq!(t.day_sets[s.days].first(), Some(d(2027, 1, 1)));
        let stations: Vec<_> = s.calls.iter().map(|c| c.station.as_str()).collect();
        assert_eq!(stations, ["ut", "utzl", "asb", "asd"]);
        assert!(s.calls[1].passing && !s.calls[0].passing);
        assert_eq!(s.calls[1].arrival, None);
        assert_eq!(s.calls[1].departure_track, None);
        let first = &s.calls[0];
        assert_eq!(first.arrival, None);
        assert_eq!(first.departure, Some(12 * 3600 + 5 * 60));
        assert_eq!(first.arrival_track, None);
        assert_eq!(first.departure_track.as_deref(), Some("7"));
        let mid = &s.calls[2];
        assert_eq!(mid.arrival, Some(12 * 3600 + 20 * 60));
        assert_eq!(mid.departure, Some(12 * 3600 + 20 * 60));
        let last = &s.calls[3];
        assert_eq!(last.arrival, Some(12 * 3600 + 32 * 60));
        assert_eq!(last.arrival_track.as_deref(), Some("4b"));
        assert_eq!(last.departure_track, None);
        assert_eq!(s.train_numbers, [(2744, 0..4)]);
        assert_eq!(s.modes, [("IC".to_string(), 0..4)]);
    }

    #[test]
    fn arrival_and_departure_tracks_differ() {
        let t = parse(archive("timetbls.dat")).unwrap();
        let s = t.services.iter().find(|s| s.id == 3).unwrap();
        let call = &s.calls[1];
        assert_eq!(call.arrival_track.as_deref(), Some("2"));
        assert_eq!(call.departure_track.as_deref(), Some("3"));
    }

    #[test]
    fn midnight_and_footnote_dates() {
        let t = parse(archive("timetbls.dat")).unwrap();
        let s = t.services.iter().find(|s| s.id == 2).unwrap();
        assert_eq!(
            t.day_sets[s.days].iter().collect::<Vec<_>>(),
            [
                d(2027, 1, 2),
                d(2027, 1, 4),
                d(2027, 1, 6),
                d(2027, 1, 8),
                d(2027, 1, 10)
            ]
        );
        assert_eq!(s.calls[0].departure, Some(23 * 3600 + 50 * 60));
        assert_eq!(s.calls[1].arrival, Some(24 * 3600 + 5 * 60));
        assert_eq!(s.calls[2].arrival, Some(27 * 3600 + 10 * 60));
    }

    #[test]
    fn train_number_change_indexes_full_call_list() {
        let t = parse(archive("timetbls.dat")).unwrap();
        let s = t.services.iter().find(|s| s.id == 3).unwrap();
        assert_eq!(s.calls.len(), 4);
        assert!(s.calls[2].passing);
        // Stops 1..2 and 2..3: the second stop is call 1, the third is call 3.
        assert_eq!(s.train_numbers, [(100, 0..2), (200, 1..4)]);
        assert_eq!(s.attributes, [("BAR".to_string(), 0..4)]);
    }

    #[test]
    fn malformed_records_are_skipped() {
        let t = parse(archive("timetbls.dat")).unwrap();
        // Service 4 has an unparsable time on a stop and still parses.
        let s = t.services.iter().find(|s| s.id == 4).unwrap();
        assert_eq!(s.calls.len(), 2);
    }

    #[test]
    fn decodes_windows_1252() {
        assert_eq!(decode(b"Li\xe8ge \x80"), "Liège €");
    }

    #[test]
    #[ignore = "needs the real archive: IFF_ZIP=path cargo test iff_full -- --ignored --nocapture"]
    fn iff_full() {
        let path = std::env::var("IFF_ZIP").unwrap();
        let start = std::time::Instant::now();
        let t = parse(std::fs::File::open(path).unwrap()).unwrap();
        println!("parsed in {:?}", start.elapsed());
        println!("valid {:?}", t.validity);
        let calls: usize = t.services.iter().map(|s| s.calls.len()).sum();
        let stops: usize = t
            .services
            .iter()
            .map(|s| s.calls.iter().filter(|c| !c.passing).count())
            .sum();
        println!("services {} calls {calls} stops {stops}", t.services.len());
        let mut numbers = std::collections::HashSet::new();
        let mut by_company: HashMap<u32, usize> = HashMap::new();
        let mut by_mode: HashMap<&str, usize> = HashMap::new();
        for s in &t.services {
            *by_company.entry(s.company).or_default() += 1;
            for (n, _) in &s.train_numbers {
                numbers.insert(*n);
            }
            if let Some((m, _)) = s.modes.first() {
                *by_mode.entry(m).or_default() += 1;
            }
        }
        println!("distinct train numbers {}", numbers.len());
        let mut c: Vec<_> = by_company.into_iter().collect();
        c.sort_by_key(|x| std::cmp::Reverse(x.1));
        for (id, n) in c {
            let name = t
                .companies
                .iter()
                .find(|c| c.id == id)
                .map(|c| c.name.as_str());
            println!("company {id} {name:?}: {n}");
        }
        let mut m: Vec<_> = by_mode.into_iter().collect();
        m.sort_by_key(|x| std::cmp::Reverse(x.1));
        println!("modes {m:?}");
        let with = t.stations.iter().filter(|s| s.position.is_some()).count();
        println!("stations {} with position {with}", t.stations.len());
        let empty = t
            .services
            .iter()
            .filter(|s| t.day_sets[s.days].is_empty())
            .count();
        println!("services without dates {empty}");
        let target = d(2026, 12, 9);
        let mut shown = 0;
        for s in &t.services {
            let ic = s.modes.first().is_some_and(|(m, _)| m == "IC");
            let idx = |code: &str| s.calls.iter().position(|c| c.station == code && !c.passing);
            if let (true, true, Some(a), Some(b)) = (
                ic,
                t.day_sets[s.days].contains(target),
                idx("ut"),
                idx("asd"),
            ) && a < b
                && shown < 3
            {
                {
                    shown += 1;
                    let (ca, cb) = (&s.calls[a], &s.calls[b]);
                    let hm =
                        |v: Option<u32>| v.map(|v| format!("{:02}:{:02}", v / 3600, v / 60 % 60));
                    println!(
                        "service {} nr {:?}: ut dep {:?} track {:?} -> asd arr {:?} track {:?}",
                        s.id,
                        s.train_numbers,
                        hm(ca.departure),
                        ca.departure_track,
                        hm(cb.arrival),
                        cb.arrival_track
                    );
                }
            }
        }
    }
}

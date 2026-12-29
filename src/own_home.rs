//! Home made from the listener's own history (Settings › General › Home): up to ten songs a
//! day, by artists the radios of what they play agree on. This is the picking and what's
//! kept of it; the page itself is `ui::own_home`.
//!
//! A radio wanders, so one song in one radio says little. An artist played lately is asked
//! about by the radio of each of their top five songs instead, and only the other artists
//! that at least four of those five have in common are picked from. The radios are asked for
//! signed out: signed in, the account's favorites turn up in every one of them.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use futures_util::future::join_all;
use serde::{Deserialize, Serialize};

use crate::model::{Link, Thumb, Track};
use crate::ytm;
use crate::ytmapi::Api;

/// Songs a day, at most.
pub const SONGS: usize = 10;
/// Artists asked about a day, at most.
const SEEDS: usize = 4;
/// How many of an artist's top songs have their radios compared.
const RADIOS: usize = 5;
/// Fewer radios than this agree by chance.
const LEAST_RADIOS: usize = 3;
/// Requests for one artist a day, at most: their page, and a radio for each top song.
const REQUESTS: usize = 1 + RADIOS;
/// How many days a song shown stays away.
const AWAY_DAYS: i64 = 30;
/// The last songs played that are kept to seed from and to show.
const LATEST: usize = 200;
const FILE: &str = "own_home.json";

// ------------------------------------------------------------------ the history

/// What the history on this computer says.
#[derive(Clone, Debug, Default)]
pub struct Heard {
    /// Songs played and not skipped, each once, the latest first.
    pub songs: Vec<Track>,
    /// Every song played, skipped ones too (`song_key`).
    played: HashSet<String>,
}

impl Heard {
    pub fn has(&self, t: &Track) -> bool {
        self.played.contains(&song_key(t))
    }
}

/// Reads the history in `dir`: the plays of `account`, and the ones made signed out.
pub fn heard(dir: &Path, account: Option<&str>) -> anyhow::Result<Heard> {
    let Some(db) = crate::history::open_read(dir)? else { return Ok(Heard::default()) };
    let mut all: HashSet<String> = HashSet::new();
    let mut listed: HashSet<String> = HashSet::new();
    let mut latest: Vec<String> = Vec::new();
    let mut q = db.prepare("SELECT song_id, heard_ms, ended FROM plays WHERE account IS NULL OR account IS ?1 ORDER BY started_ms DESC, id DESC")?;
    let mut rows = q.query([account])?;
    while let Some(r) = rows.next()? {
        let id: String = r.get(0)?;
        let ended: String = r.get(2)?;
        let skipped = crate::history::skipped(r.get::<_, i64>(1)?.max(0) as u64, &ended);
        if !skipped && listed.insert(id.clone()) {
            latest.push(id.clone());
        }
        all.insert(id);
    }
    let mut songs = songs_played(&db, &all)?;
    let played = songs.values().map(song_key).collect();
    let songs = latest.iter().filter_map(|id| songs.remove(id)).take(LATEST).collect();
    Ok(Heard { songs, played })
}

/// The songs of `ids`, by id, for playing them.
fn songs_played(db: &rusqlite::Connection, ids: &HashSet<String>) -> anyhow::Result<HashMap<String, Track>> {
    let mut songs: HashMap<String, Track> = HashMap::new();
    let mut q = db.prepare("SELECT id, title, album_id, album, length_ms, art FROM songs")?;
    let mut rows = q.query([])?;
    while let Some(r) = rows.next()? {
        let id: String = r.get(0)?;
        if !ids.contains(&id) {
            continue;
        }
        let (album_id, album): (Option<String>, Option<String>) = (r.get(2)?, r.get(3)?);
        let length: Option<i64> = r.get(4)?;
        let art: Option<String> = r.get(5)?;
        songs.insert(id.clone(), Track {
            id,
            title: r.get(1)?,
            album: album.map(|name| Link { name, id: album_id }),
            duration: length.filter(|l| *l > 0).map(|l| (l / 1000) as u32),
            thumbs: art.into_iter().map(|url| Thumb { url, width: 544, height: 544 }).collect(),
            ..Track::default()
        });
    }
    let mut q = db.prepare("SELECT song_id, artist_id, name FROM song_artists ORDER BY song_id, pos")?;
    let mut rows = q.query([])?;
    while let Some(r) = rows.next()? {
        if let Some(t) = songs.get_mut(&r.get::<_, String>(0)?) {
            t.artists.push(Link { id: r.get(1)?, name: r.get(2)? });
        }
    }
    Ok(songs)
}

// ------------------------------------------------------------------ telling apart

/// A song by its title and first artist: YouTube Music has many under several ids (the
/// single, the album's), and one of them played, shown or refused goes for the others.
fn song_key(t: &Track) -> String {
    let artist = t.artists.first().map_or("", |a| a.name.as_str());
    format!("{}\n{}", t.title.trim().to_lowercase(), artist.to_lowercase())
}

/// Artists told apart by id, or by name where a credit has none. An unlinked credit is the
/// artist linked under that name elsewhere, if there's one.
struct Artists(HashMap<String, String>);

impl Artists {
    fn of(gathered: &[Gathered]) -> Self {
        let credits = gathered.iter().flat_map(|g| g.radios.iter().flat_map(|(_, r)| r).flat_map(|t| &t.artists).chain([&g.seed.artist]));
        Self(credits.filter_map(|a| Some((a.name.to_lowercase(), a.id.clone()?))).collect())
    }

    fn key(&self, a: &Link) -> String {
        a.id.clone().unwrap_or_else(|| {
            let name = a.name.to_lowercase();
            self.0.get(&name).cloned().unwrap_or(name)
        })
    }
}

/// The same artist, by id where both have one, else by name.
fn same_artist(a: &Link, b: &Link) -> bool {
    match (&a.id, &b.id) {
        (Some(a), Some(b)) => a == b,
        _ => a.name.to_lowercase() == b.name.to_lowercase(),
    }
}

// ------------------------------------------------------------------ the seeds

/// An artist played lately, to ask about.
#[derive(Clone, Debug, PartialEq)]
pub struct Seed {
    pub artist: Link,
    /// Their song played last, by video id, and its title: what "Because you played" names.
    song: String,
    because: String,
}

impl Seed {
    pub fn same(&self, other: &Self) -> bool {
        same_artist(&self.artist, &other.artist)
    }
}

/// The artists of `songs` (the latest first), each once. A song's first artist is the one it's
/// by; the others are often only guests on it.
pub fn seeds<'a>(songs: impl IntoIterator<Item = &'a Track>) -> Vec<Seed> {
    let mut out: Vec<Seed> = Vec::new();
    for t in songs {
        let Some(artist) = t.artists.first() else { continue };
        if out.iter().any(|s| same_artist(&s.artist, artist)) {
            continue;
        }
        out.push(Seed { artist: artist.clone(), song: t.id.clone(), because: t.title.clone() });
        if out.len() == SEEDS {
            break;
        }
    }
    out
}

// ------------------------------------------------------------------ asking

/// What YouTube Music has answered about one artist today.
#[derive(Clone, Debug)]
pub struct Gathered {
    pub seed: Seed,
    /// Their top songs, by video id. `None` until their page came.
    top: Option<Vec<String>>,
    /// The radios that came, by the song each is of.
    radios: Vec<(String, Vec<Track>)>,
    /// How many requests YouTube Music has had for them today.
    asked: usize,
    /// Something asked for didn't come.
    pub failed: bool,
}

impl Gathered {
    pub fn new(seed: Seed, asked: usize) -> Self {
        Self { seed, top: None, radios: Vec::new(), asked, failed: false }
    }

    /// The radios with songs in them.
    fn came(&self) -> impl Iterator<Item = &Vec<Track>> {
        self.radios.iter().map(|(_, r)| r).filter(|r| !r.is_empty())
    }

    /// Whether enough radios came to compare.
    pub fn ready(&self) -> bool {
        self.came().count() >= LEAST_RADIOS
    }

    /// The top songs whose radio hasn't come, as many as may still be asked for today.
    fn missing(&self) -> Vec<String> {
        let left = REQUESTS.saturating_sub(self.asked);
        let top = self.top.iter().flatten().filter(|id| !self.radios.iter().any(|(of, _)| of == *id));
        top.take(left).cloned().collect()
    }

    /// Whether asking (again) can still bring enough radios today.
    pub fn can_ask(&self) -> bool {
        let more = match &self.top {
            // Their page comes first, and takes one.
            None => REQUESTS.saturating_sub(self.asked + 1).min(RADIOS),
            Some(_) => self.missing().len(),
        };
        more > 0 && self.came().count() + more >= LEAST_RADIOS
    }

    /// One that never got to YouTube Music isn't counted: a morning offline would use up the
    /// day's.
    fn count<T>(&mut self, answer: &anyhow::Result<T>) {
        if answer.as_ref().err().is_none_or(|e| !crate::backend::unreachable(e)) {
            self.asked += 1;
        }
    }

    async fn ask(mut self, api: &Api) -> Self {
        self.failed = false;
        if let Err(e) = self.ask_top(api).await {
            log::warn!("own home: top songs of {}: {e:#}", self.seed.artist.name);
            self.failed = true;
            return self;
        }
        let missing = self.missing();
        // One page of each is enough: a limit of one song asks for no more.
        let radios = join_all(missing.iter().map(|id| ytm::radio(api, id, None, false, 1))).await;
        for (id, radio) in missing.into_iter().zip(radios) {
            self.count(&radio);
            match radio {
                Ok(r) => self.radios.push((id, r.tracks)),
                Err(e) => {
                    log::warn!("own home: radio of {id}: {e:#}");
                    self.failed = true;
                }
            }
        }
        log::info!("own home: {} radios for {}, {} requests today", self.radios.len(), self.seed.artist.name, self.asked);
        self
    }

    async fn ask_top(&mut self, api: &Api) -> anyhow::Result<()> {
        if self.top.is_some() {
            return Ok(());
        }
        if self.seed.artist.id.is_none() {
            let found = ytm::song_artist(api, &self.seed.song, &self.seed.artist.name, false).await;
            self.count(&found);
            self.seed.artist.id = found?;
        }
        // An artist without a page has no top songs to go by.
        let Some(id) = self.seed.artist.id.clone() else {
            self.top = Some(Vec::new());
            return Ok(());
        };
        let page = ytm::artist(api, &id, false).await;
        self.count(&page);
        self.top = Some(page?.top.iter().take(RADIOS).map(|t| t.id.clone()).collect());
        Ok(())
    }
}

/// Asks for what's still missing of `have`.
pub async fn ask(api: &Api, have: Vec<Gathered>) -> Vec<Gathered> {
    let asks = have.into_iter().map(|g| async move { if g.can_ask() { g.ask(api).await } else { g } });
    join_all(asks).await
}

// ------------------------------------------------------------------ the rule

/// A song suggested, and the title of the song played that brought it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pick {
    pub track: Track,
    pub because: String,
}

/// In how many of the `radios` that came an artist has to be: four of five, and 80% of
/// fewer. `None` when there are too few to tell.
fn bar(radios: usize) -> Option<usize> {
    (radios >= LEAST_RADIOS).then(|| (radios * 4).div_ceil(5))
}

/// The songs to pick from for one artist played: by the other artists enough of its radios
/// share, the song that's in the most radios first, then the one by the artist who is.
fn agreed<'a>(of: &'a Gathered, artists: &Artists) -> Vec<&'a Track> {
    let Some(bar) = bar(of.came().count()) else { return Vec::new() };
    let own = artists.key(&of.seed.artist);
    let mut radios_of: HashMap<String, usize> = HashMap::new();
    for radio in of.came() {
        let on: HashSet<String> = radio.iter().flat_map(|t| &t.artists).map(|a| artists.key(a)).collect();
        for a in on {
            *radios_of.entry(a).or_default() += 1;
        }
    }
    let mut songs: Vec<(usize, usize, &Track)> = Vec::new();
    let mut place: HashMap<String, usize> = HashMap::new();
    for radio in of.came() {
        let mut here = HashSet::new();
        for t in radio {
            let key = song_key(t);
            if !here.insert(key.clone()) {
                continue;
            }
            if let Some(&i) = place.get(&key) {
                songs[i].0 += 1;
                continue;
            }
            let Some(artist) = t.artists.first() else { continue };
            let in_radios = radios_of.get(&artists.key(artist)).copied().unwrap_or(0);
            if in_radios < bar || t.artists.iter().any(|a| artists.key(a) == own) {
                continue;
            }
            place.insert(key, songs.len());
            songs.push((1, in_radios, t));
        }
    }
    songs.sort_by_key(|&(n, artist, _)| (Reverse(n), Reverse(artist)));
    songs.into_iter().map(|(.., t)| t).collect()
}

/// The day's songs: one from each artist played in turn, no artist twice, none that's `away`.
/// Fewer than [`SONGS`] when that's all there is: nothing is added to fill it up.
pub fn pick(gathered: &[Gathered], away: impl Fn(&Track) -> bool) -> Vec<Pick> {
    let artists = Artists::of(gathered);
    let mut from: Vec<_> = gathered.iter().map(|g| (&g.seed.because, agreed(g, &artists).into_iter())).collect();
    let mut taken: HashSet<String> = HashSet::new();
    let mut picks: Vec<Pick> = Vec::new();
    loop {
        let before = picks.len();
        for (because, songs) in &mut from {
            if picks.len() == SONGS {
                return picks;
            }
            let Some(t) = songs.find(|t| !away(t) && !t.artists.iter().any(|a| taken.contains(&artists.key(a)))) else { continue };
            taken.extend(t.artists.iter().map(|a| artists.key(a)));
            picks.push(Pick { track: t.clone(), because: (*because).clone() });
        }
        if picks.len() == before {
            return picks;
        }
    }
}

// ------------------------------------------------------------------ the day's list

/// What's kept between launches. Days are since 1970, here (`recap::today`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    /// The day `picks` are for.
    day: i64,
    picks: Vec<Pick>,
    /// The day each song was last shown (`song_key`).
    shown: HashMap<String, i64>,
    /// Songs marked "Not for me" (`song_key`), for good.
    refused: BTreeSet<String>,
    /// How many requests each artist (by name) has had on `asked_day`.
    asked: HashMap<String, usize>,
    asked_day: i64,
}

impl Saved {
    /// What `dir` has; a file that isn't there, or can't be read, starts it over.
    pub fn load(dir: &Path) -> Self {
        let bytes = match std::fs::read(dir.join(FILE)) {
            Ok(bytes) => bytes,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    log::warn!("own home: couldn't read {FILE}: {e}");
                }
                return Self::default();
            }
        };
        serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            log::warn!("own home: {FILE} is broken, starting over: {e}");
            Self::default()
        })
    }

    pub fn store(&self, dir: &Path) {
        let written = serde_json::to_vec(self).map_err(std::io::Error::from).and_then(|json| crate::cache::write_atomic(&dir.join(FILE), &json));
        if let Err(e) = written {
            log::warn!("own home: couldn't save {FILE}: {e}");
        }
    }

    /// The last list made, today's or an earlier day's (see [`Saved::is_for`]).
    pub fn picks(&self) -> &[Pick] {
        &self.picks
    }

    pub fn is_for(&self, today: i64) -> bool {
        self.day == today
    }

    /// `picks` is the list from now until tomorrow.
    pub fn start(&mut self, today: i64, picks: Vec<Pick>) {
        self.day = today;
        self.picks = picks;
        self.shown.retain(|_, day| today - *day <= AWAY_DAYS);
    }

    /// Notes that `t` was shown today; false if it was already.
    pub fn note_shown(&mut self, today: i64, t: &Track) -> bool {
        self.shown.insert(song_key(t), today) != Some(today)
    }

    /// Whether `t` isn't to be suggested today: marked "Not for me", or shown in the last
    /// 30 days.
    pub fn away(&self, today: i64, t: &Track) -> bool {
        let key = song_key(t);
        self.refused.contains(&key) || self.shown.get(&key).is_some_and(|day| today - day <= AWAY_DAYS)
    }

    /// "Not for me" on the `i`th song: out of the list, and never suggested again.
    pub fn refuse(&mut self, i: usize) -> Option<Pick> {
        if i >= self.picks.len() {
            return None;
        }
        let pick = self.picks.remove(i);
        self.refused.insert(song_key(&pick.track));
        Some(pick)
    }

    /// Takes back [`Saved::refuse`]: where the song went back to, if the list is still that `day`'s.
    pub fn put_back(&mut self, day: i64, i: usize, pick: Pick) -> Option<usize> {
        self.refused.remove(&song_key(&pick.track));
        if self.day != day {
            return None;
        }
        let i = i.min(self.picks.len());
        self.picks.insert(i, pick);
        Some(i)
    }

    /// The day the list is for.
    pub fn day(&self) -> i64 {
        self.day
    }

    /// How many requests `seed` has had today, over every launch.
    pub fn asked(&self, today: i64, seed: &Seed) -> usize {
        if self.asked_day != today {
            return 0;
        }
        self.asked.get(&seed.artist.name.to_lowercase()).copied().unwrap_or(0)
    }

    pub fn note_asked(&mut self, today: i64, gathered: &[Gathered]) {
        if self.asked_day != today {
            self.asked.clear();
            self.asked_day = today;
        }
        self.asked.extend(gathered.iter().map(|g| (g.seed.artist.name.to_lowercase(), g.asked)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real answer, cut down: in how many of five radios each artist and song was.
    const RADIOS_OF_ONE: &str = r#"{
        "artists": [["Kendrick Lamar", 5], ["Eminem", 5], ["Travis Scott", 4], ["Childish Gambino", 4], ["Miguel", 3], ["Fetty Wap", 3], ["Khalid", 2]],
        "songs": [
            {"title": "Money Trees (feat. Jay Rock)", "by": "Kendrick Lamar", "n": 4},
            {"title": "Les", "by": "Childish Gambino", "n": 4},
            {"title": "Mockingbird", "by": "Eminem", "n": 3},
            {"title": "goosebumps", "by": "Travis Scott", "n": 3},
            {"title": "Sure Thing", "by": "Miguel", "n": 3},
            {"title": "Superman (feat. Dina Rae)", "by": "Eminem", "n": 2},
            {"title": "Trap Queen", "by": "Fetty Wap", "n": 2},
            {"title": "Alright", "by": "Kendrick Lamar", "n": 1},
            {"title": "BUTTERFLY EFFECT", "by": "Travis Scott", "n": 1},
            {"title": "679 (feat. Monty)", "by": "Fetty Wap", "n": 1},
            {"title": "Better", "by": "Khalid", "n": 1},
            {"title": "Young Dumb & Broke", "by": "Khalid", "n": 1}
        ]
    }"#;

    #[derive(Deserialize)]
    struct Counts {
        artists: Vec<(String, usize)>,
        songs: Vec<CountedSong>,
    }

    #[derive(Deserialize)]
    struct CountedSong {
        title: String,
        by: String,
        n: usize,
    }

    fn song(title: &str, by: &str) -> Track {
        let artists = by.split(" & ").map(|name| Link { name: name.into(), id: Some(format!("UC{name}")) }).collect();
        Track { id: format!("{title}/{by}"), title: title.into(), artists, ..Track::default() }
    }

    fn seed(name: &str) -> Seed {
        Seed { artist: Link { name: name.into(), id: Some(format!("UC{name}")) }, song: "x".into(), because: format!("A song by {name}") }
    }

    fn gathered(name: &str, radios: Vec<Vec<Track>>) -> Gathered {
        let radios: Vec<_> = radios.into_iter().enumerate().map(|(i, r)| (format!("top {i}"), r)).collect();
        Gathered { top: Some(radios.iter().map(|(id, _)| id.clone()).collect()), asked: 1 + radios.len(), radios, ..Gathered::new(seed(name), 0) }
    }

    /// Five radios with the counts of `RADIOS_OF_ONE`: each artist's songs one after the
    /// other, a radio each, and the artist played in every one.
    fn five_radios(name: &str) -> Gathered {
        let counts: Counts = serde_json::from_str(RADIOS_OF_ONE).unwrap();
        let mut radios = vec![vec![song("Their own", name)]; 5];
        for (artist, n) in &counts.artists {
            let songs: Vec<&str> = counts.songs.iter().filter(|s| &s.by == artist).flat_map(|s| std::iter::repeat_n(s.title.as_str(), s.n)).collect();
            assert_eq!(songs.len(), *n, "{artist}");
            for (radio, title) in radios.iter_mut().zip(songs) {
                radio.push(song(title, artist));
            }
        }
        gathered(name, radios)
    }

    fn titles(picks: &[Pick]) -> Vec<&str> {
        picks.iter().map(|p| p.track.title.as_str()).collect()
    }

    #[test]
    fn only_artists_in_four_of_five_radios_are_picked_the_most_shared_song_first() {
        let picks = pick(&[five_radios("Played")], |_| false);
        // Not Miguel's or Fetty Wap's, in three, nor the artist's own, in all five.
        assert_eq!(titles(&picks), ["Money Trees (feat. Jay Rock)", "Les", "Mockingbird", "goosebumps"]);
        assert!(picks.iter().all(|p| p.because == "A song by Played"));
    }

    #[test]
    fn with_fewer_radios_the_bar_is_80_percent_and_below_three_there_is_none() {
        assert_eq!([0, 1, 2, 3, 4, 5].map(bar), [None, None, None, Some(3), Some(4), Some(4)]);
        let radio = |also: &[&str]| std::iter::once("Always").chain(also.iter().copied()).map(|a| song("One", a)).collect::<Vec<_>>();
        let three = gathered("Played", vec![radio(&["Twice"]), radio(&["Twice"]), radio(&[])]);
        assert_eq!(pick(&[three], |_| false).len(), 1, "two of three isn't enough");
        let four = gathered("Played", vec![radio(&["Thrice"]), radio(&["Thrice"]), radio(&["Thrice"]), radio(&[])]);
        assert_eq!(pick(&[four], |_| false).len(), 1, "nor three of four");
        let two = gathered("Played", vec![radio(&[]), radio(&[])]);
        assert!(!two.ready() && pick(&[two], |_| false).is_empty());
        // One that came empty is one that didn't come.
        assert!(!gathered("Played", vec![radio(&[]), radio(&[]), Vec::new()]).ready());
    }

    #[test]
    fn artists_go_by_their_id_and_by_name_without_one() {
        let unlinked = |title: &str, name: &str| Track { artists: vec![Link { name: name.into(), id: None }], ..song(title, name) };
        // Linked in two, only named in the third: one artist.
        let g = gathered("Played", vec![vec![song("A", "Mixed")], vec![song("A", "Mixed")], vec![unlinked("A", "mixed")]]);
        assert_eq!(pick(&[g], |_| false).len(), 1);
        // The artist played, named without a link, is still left out.
        let g = gathered("Played", vec![vec![unlinked("Own", "PLAYED")]; 3]);
        assert!(pick(&[g], |_| false).is_empty());
        // Two artists of one name aren't added up.
        let other = |t: Track| Track { artists: vec![Link { name: "Same".into(), id: Some("UCother".into()) }], ..t };
        let g = gathered("Played", vec![vec![song("A", "Same")], vec![song("A", "Same")], vec![other(song("A", "Same"))]]);
        assert!(pick(&[g], |_| false).is_empty());
    }

    #[test]
    fn the_artists_played_take_turns() {
        let radios = |names: &[&str]| vec![names.iter().map(|n| song("One", n)).collect::<Vec<_>>(); 5];
        let picks = pick(&[gathered("First", radios(&["A1", "A2", "A3"])), gathered("Second", radios(&["B1"])), gathered("Third", radios(&["C1", "C2"]))], |_| false);
        let by: Vec<&str> = picks.iter().map(|p| p.track.artists[0].name.as_str()).collect();
        assert_eq!(by, ["A1", "B1", "C1", "A2", "C2", "A3"]);
        assert_eq!(picks[1].because, "A song by Second");
    }

    #[test]
    fn ten_at_most_and_never_filled_up() {
        let names: Vec<String> = (0..14).map(|i| format!("Artist {i}")).collect();
        let radio: Vec<Track> = names.iter().map(|n| song("One", n)).collect();
        assert_eq!(pick(&[gathered("Played", vec![radio.clone(); 5])], |_| false).len(), SONGS);
        assert_eq!(pick(&[gathered("Played", vec![radio[..7].to_vec(); 5])], |_| false).len(), 7);
    }

    #[test]
    fn an_artist_is_on_the_list_once_as_a_guest_too() {
        let radio = vec![song("One", "A"), song("Two", "A"), song("Three", "B & A"), song("Four", "C")];
        let picks = pick(&[gathered("First", vec![radio.clone(); 5]), gathered("Second", vec![radio; 5])], |_| false);
        assert_eq!(titles(&picks), ["One", "Four"]);
    }

    #[test]
    fn what_is_away_gives_way_to_the_next_song_by_the_artist() {
        let radio = vec![song("Heard", "A"), song("New", "A")];
        let picks = pick(&[gathered("Played", vec![radio; 5])], |t| t.title == "Heard");
        assert_eq!(titles(&picks), ["New"]);
    }

    #[test]
    fn the_artists_played_last_are_asked_about_each_once() {
        let songs: Vec<Track> = [("1", "A"), ("2", "A"), ("3", "B & A"), ("4", "C"), ("5", "D"), ("6", "E")].map(|(t, a)| song(t, a)).to_vec();
        let s = seeds(&songs);
        assert_eq!(s.iter().map(|s| (s.artist.name.as_str(), s.because.as_str())).collect::<Vec<_>>(), [("A", "1"), ("B", "3"), ("C", "4"), ("D", "5")]);
        assert_eq!(seeds(&songs[..1]).len(), 1);
        assert!(seeds(&[Track::default()]).is_empty());
    }

    #[test]
    fn no_more_than_six_requests_an_artist_a_day() {
        let top = |n: usize| Some((0..n).map(|i| i.to_string()).collect::<Vec<_>>());
        let fresh = Gathered::new(seed("A"), 0);
        assert!(fresh.can_ask() && !fresh.ready());
        // Their page came, and two of the radios: three are missing, and allowed.
        let half = Gathered { top: top(5), radios: vec![("0".into(), vec![song("x", "B")]), ("1".into(), vec![song("x", "B")])], ..Gathered::new(seed("A"), 3) };
        assert_eq!(half.missing(), ["2", "3", "4"]);
        assert!(half.can_ask());
        // All six used: nothing more today, not after a restart either.
        assert!(!Gathered { asked: 6, ..half.clone() }.can_ask());
        assert!(!Gathered::new(seed("A"), 6).can_ask());
        // Asking wouldn't bring the three radios it takes.
        assert!(!Gathered::new(seed("A"), 3).can_ask());
        assert!(!Gathered { top: top(2), ..Gathered::new(seed("A"), 1) }.can_ask());

        let mut saved = Saved::default();
        saved.note_asked(100, &[Gathered { asked: 4, ..half }]);
        assert_eq!([saved.asked(100, &seed("A")), saved.asked(100, &seed("B")), saved.asked(101, &seed("A"))], [4, 0, 0]);
    }

    fn a_list() -> Vec<Pick> {
        ["One", "Two", "Three"].map(|t| Pick { track: song(t, t), because: "Played".into() }).to_vec()
    }

    #[test]
    fn a_list_stays_all_day_and_a_new_day_wants_another() {
        let dir = temp_dir("day");
        let mut saved = Saved::load(&dir);
        assert!(!saved.is_for(20_000) && saved.picks().is_empty(), "nothing kept yet");
        saved.start(20_000, a_list());
        saved.store(&dir);
        // The same ones after a restart, and the day after they're another day's.
        let again = Saved::load(&dir);
        assert_eq!(again, saved);
        assert!(again.is_for(20_000) && !again.is_for(20_001));
        assert_eq!(titles(again.picks()), ["One", "Two", "Three"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_song_shown_stays_away_for_30_days() {
        let mut saved = Saved::default();
        let one = song("One", "One");
        assert!(saved.note_shown(100, &one));
        assert!(!saved.note_shown(100, &one), "noted already");
        assert!(saved.away(101, &one) && saved.away(130, &one));
        assert!(!saved.away(131, &one));
        // The same song under another id is the same song, one never shown isn't away.
        assert!(saved.away(101, &Track { id: "another".into(), ..one.clone() }));
        assert!(!saved.away(101, &song("Two", "One")));
        // Forgotten once it's of no more use.
        saved.start(120, Vec::new());
        assert_eq!(saved.shown.len(), 1);
        saved.start(131, Vec::new());
        assert!(saved.shown.is_empty());
    }

    #[test]
    fn not_for_me_is_for_good_unless_it_is_undone() {
        let mut saved = Saved::default();
        saved.start(100, a_list());
        let two = saved.refuse(1).unwrap();
        assert_eq!(titles(saved.picks()), ["One", "Three"]);
        assert!(saved.away(100, &two.track) && saved.away(100_000, &two.track));
        // Undone, it's back in its place, and may be suggested again.
        assert_eq!(saved.put_back(100, 1, two.clone()), Some(1));
        assert_eq!(saved.picks(), a_list());
        assert!(!saved.away(100, &two.track));
        // Undone past midnight: it isn't on the new day's list, but isn't refused either.
        let two = saved.refuse(1).unwrap();
        saved.start(101, Vec::new());
        assert_eq!(saved.put_back(100, 1, two.clone()), None);
        assert!(saved.picks().is_empty() && !saved.away(101, &two.track));
        assert_eq!(saved.refuse(0), None);
    }

    #[test]
    fn a_missing_or_broken_file_starts_over() {
        let dir = temp_dir("broken");
        assert_eq!(Saved::load(&dir), Saved::default());
        for broken in ["", "{", "[]", r#"{"day": "today"}"#] {
            std::fs::write(dir.join(FILE), broken).unwrap();
            assert_eq!(Saved::load(&dir), Saved::default(), "{broken:?}");
        }
        // One from a version that kept less still reads.
        std::fs::write(dir.join(FILE), r#"{"refused": ["one\none"]}"#).unwrap();
        assert!(Saved::load(&dir).away(1, &song("One", "One")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_history_gives_the_songs_played_last_without_the_skips() {
        let dir = temp_dir("history");
        let db = crate::history::open_for_tests(&dir);
        db.execute_batch(
            "INSERT INTO songs (id, title, length_ms, art) VALUES ('a', 'First', 200000, 'https://example.com/a'), ('b', 'Skipped', NULL, NULL), ('c', 'Second', NULL, NULL), ('d', 'Someone else''s', NULL, NULL);
            INSERT INTO song_artists (song_id, pos, artist_id, name) VALUES ('a', 1, NULL, 'Guest'), ('a', 0, 'UCa', 'Artist A'), ('c', 0, NULL, 'Artist C');
            INSERT INTO plays (song_id, account, started_ms, utc_offset_min, heard_ms, ended) VALUES
                ('a', NULL, 1000, 0, 3500, 'quit'), ('c', 'me', 2000, 0, 40000, 'changed'), ('a', NULL, 3000, 0, 0, 'open'), ('b', NULL, 4000, 0, 2000, 'changed'), ('d', 'you', 5000, 0, 90000, 'done');",
        )
        .unwrap();
        drop(db);
        let mine = heard(&dir, Some("me")).unwrap();
        assert_eq!(mine.songs.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(), ["First", "Second"]);
        assert_eq!(mine.songs[0].artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["Artist A", "Guest"]);
        assert_eq!(mine.songs[0].duration, Some(200));
        assert!(mine.has(&mine.songs[1]) && mine.has(&Track { title: "skipped".into(), ..Track::default() }), "a skipped one was heard");
        // Signed out, another's plays don't show.
        assert_eq!(heard(&dir, None).unwrap().songs.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(heard(&dir, None).unwrap().songs.is_empty(), "no history yet");
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ytm-own-home-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}

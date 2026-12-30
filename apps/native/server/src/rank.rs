//! Recommendation scoring: the owner's own listening turned into a taste, and suggestions ranked by
//! it. Only arithmetic: recommend.rs gathers the signals and the candidates.

use std::collections::{HashMap, HashSet};

use crate::types::{Named, Suggestion, Track, TrackId};

/// One thing the owner did with a song. `Import` is a song that came in with an imported playlist:
/// a weak like. `Dislike` is "Not for me".
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SignalKind {
    Like,
    Import,
    Ended,
    /// Stopped partway, after this share of the song: 0 to 1.
    Play(f64),
    Skip,
    /// One of several skips in a row. The mood was wrong, more than the song.
    RunSkip,
    Dislike,
}

impl SignalKind {
    fn weight(self) -> f64 {
        match self {
            SignalKind::Like => 3.0,
            SignalKind::Import | SignalKind::Ended => 1.0,
            // Nothing up to half of the song, then more the closer it came to the end.
            SignalKind::Play(share) => (share * 2.0 - 1.0).clamp(0.0, 1.0),
            SignalKind::Skip => -1.0,
            SignalKind::RunSkip => -0.25,
            SignalKind::Dislike => -5.0,
        }
    }
}

pub struct Signal<'a> {
    pub track_id: &'a TrackId,
    pub artists: &'a [Named],
    pub kind: SignalKind,
    pub at: i64,
}

pub const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// A signal counts half as much after this long.
const HALF_LIFE_MS: f64 = 30.0 * DAY_MS as f64;
/// A listen that stops before this, short of the end, is a skip.
pub const SKIP_MS: i64 = 30_000;
/// This many "Not for me" songs from one artist, and the artist is no longer suggested.
const BLOCK_AFTER_DISLIKES: usize = 2;
/// A song whose own score is at or below this is not suggested: two skips in the last 30 days.
const UNWANTED_SCORE: f64 = -1.0;
/// This many skips one after another are a run.
const SKIP_RUN: usize = 3;
/// Skips further apart than this don't belong to one run.
const RUN_GAP_MS: i64 = 10 * 60 * 1000;

pub fn play_signal(ms_listened: i64, ended: bool, duration_ms: i64) -> SignalKind {
    match (ended, ms_listened < SKIP_MS) {
        (true, _) => SignalKind::Ended,
        (false, true) => SignalKind::Skip,
        // A song of unknown length says nothing.
        (false, false) if duration_ms <= 0 => SignalKind::Play(0.0),
        (false, false) => {
            SignalKind::Play((ms_listened as f64 / duration_ms as f64).clamp(0.0, 1.0))
        }
    }
}

/// Turn each skip that is part of a run into a `RunSkip`. `plays` are in the order they were played.
pub fn soften_runs(plays: &mut [(TrackId, i64, SignalKind)]) {
    let one_run = |a: &(TrackId, i64, SignalKind), b: &(TrackId, i64, SignalKind)| {
        a.2 == SignalKind::Skip && b.2 == SignalKind::Skip && b.1 - a.1 <= RUN_GAP_MS
    };
    for run in plays.chunk_by_mut(one_run).filter(|run| run.len() >= SKIP_RUN) {
        for (_, _, kind) in run {
            *kind = SignalKind::RunSkip;
        }
    }
}

/// Artists are matched by name: one artist can come with an id from one page and none from another.
pub fn artist_key(name: &str) -> String {
    name.trim().to_lowercase()
}

#[derive(Default)]
pub struct Taste {
    pub tracks: HashMap<TrackId, f64>,
    artists: HashMap<String, f64>,
    disliked: HashSet<TrackId>,
    blocked_artists: HashSet<String>,
    last_played: HashMap<TrackId, i64>,
    /// The key of each artist the owner picked, by YouTube id. A song credits an artist by a shorter
    /// name than the artist's page ("Mock Artist" against "模擬 - Mock Artist"); the id is the same.
    picked: HashMap<String, String>,
}

impl Taste {
    /// An artist's key: a picked artist's, when the id is one, else its name's.
    fn key_of(&self, artist: Option<&Named>) -> String {
        let Some(artist) = artist else {
            return String::new();
        };
        let picked =
            self.picked.get(&artist.id).filter(|key| !artist.id.is_empty() && !key.is_empty());
        picked.cloned().unwrap_or_else(|| artist_key(&artist.name))
    }

    fn of_track(&self, id: &TrackId) -> f64 {
        self.tracks.get(id).copied().unwrap_or_default()
    }

    fn of_artist(&self, key: &str) -> f64 {
        self.artists.get(key).copied().unwrap_or_default()
    }

    /// False for a song marked "Not for me", by a blocked artist, or skipped again and again lately.
    fn wants(&self, track: &Track) -> bool {
        !self.disliked.contains(&track.id)
            && !track.artists.iter().any(|a| self.blocked_artists.contains(&self.key_of(Some(a))))
            && self.of_track(&track.id) > UNWANTED_SCORE
    }
}

/// Sum the signals per song and per artist, each weighed down by its age. An artist the owner picked
/// on first launch counts as much as a like, and does not fade: the owner said so outright.
pub fn build_taste<'a>(
    signals: impl IntoIterator<Item = Signal<'a>>,
    now: i64,
    picked: &[Named],
) -> Taste {
    let mut taste = Taste {
        picked: picked.iter().map(|a| (a.id.clone(), artist_key(&a.name))).collect(),
        ..Taste::default()
    };
    let mut dislikes: HashMap<String, HashSet<TrackId>> = HashMap::new();
    for s in signals {
        let age = (now - s.at).max(0) as f64;
        let value = s.kind.weight() * 0.5f64.powf(age / HALF_LIFE_MS);
        *taste.tracks.entry(s.track_id.clone()).or_default() += value;
        match s.kind {
            SignalKind::Dislike => {
                taste.disliked.insert(s.track_id.clone());
            }
            SignalKind::Ended | SignalKind::Play(_) | SignalKind::Skip | SignalKind::RunSkip => {
                let last = taste.last_played.entry(s.track_id.clone()).or_default();
                *last = s.at.max(*last);
            }
            SignalKind::Like | SignalKind::Import => {}
        }
        for artist in s.artists {
            let key = taste.key_of(Some(artist));
            if key.is_empty() {
                continue;
            }
            if s.kind == SignalKind::Dislike {
                dislikes.entry(key.clone()).or_default().insert(s.track_id.clone());
            }
            *taste.artists.entry(key).or_default() += value;
        }
    }
    for artist in picked {
        let key = artist_key(&artist.name);
        if !key.is_empty() {
            *taste.artists.entry(key).or_default() += SignalKind::Like.weight();
        }
    }
    taste.blocked_artists = dislikes
        .into_iter()
        .filter(|(_, songs)| songs.len() >= BLOCK_AFTER_DISLIKES)
        .map(|(key, _)| key)
        .collect();
    taste
}

/// A song a source offered, and the artist whose song or page led to it.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub track: Track,
    pub seed: String,
    /// How strongly the source offered it: 1 for the first song of a list that counts in full.
    pub points: f64,
}

/// The last song of a source's list gets about this share of the first one's points.
const LAST_SHARE: f64 = 0.5;

/// A source's list as candidates. Its order counts: YouTube puts its best guesses first. `weight` is
/// how much the whole list counts.
pub fn offers(seed: &str, songs: Vec<Track>, weight: f64) -> Vec<Candidate> {
    let count = songs.len() as f64;
    let points = |place: usize| weight * (1.0 - (1.0 - LAST_SHARE) * place as f64 / count);
    let offer = |(place, track)| Candidate { track, seed: seed.to_owned(), points: points(place) };
    songs.into_iter().enumerate().map(offer).collect()
}

pub struct RankOptions {
    pub now: i64,
    pub limit: usize,
    /// At most this many songs per artist.
    pub per_artist: usize,
}

/// About this share of a list goes to artists the owner does not play yet.
const NEW_SHARE: f64 = 0.3;

/// Positive and negative scores, compressed so that one huge artist does not drown the rest.
fn lift(score: f64) -> f64 {
    score.abs().ln_1p().copysign(score)
}

/// Rank candidates for the owner. A song offered by several seeds collects points from each, more
/// when the owner likes the seed; the owner's feelings about the song and its artist add or take
/// away. Then: unwanted songs and those played in the last day go, each artist gets at most
/// `per_artist` songs, and about NEW_SHARE of the list goes to new artists, spread through it.
pub fn rank(taste: &Taste, candidates: Vec<Candidate>, options: &RankOptions) -> Vec<Suggestion> {
    struct Scored {
        track: Track,
        seed: String,
        score: f64,
        seed_lift: f64,
    }
    let mut scored: Vec<Scored> = Vec::new();
    let mut places: HashMap<TrackId, usize> = HashMap::new();
    for Candidate { track, seed, points } in candidates {
        let seed_lift = lift(taste.of_artist(&artist_key(&seed))).max(0.0);
        let offer = points * (1.0 + seed_lift);
        if let Some(place) = places.get(&track.id) {
            let found = &mut scored[*place];
            found.score += offer;
            if seed_lift > found.seed_lift {
                found.seed = seed;
                found.seed_lift = seed_lift;
            }
            continue;
        }
        let own = lift(taste.of_track(&track.id));
        let artist = lift(taste.of_artist(&taste.key_of(track.artists.first())));
        places.insert(track.id.clone(), scored.len());
        scored.push(Scored { track, seed, score: offer + own + artist, seed_lift });
    }
    scored.sort_by(|a, b| b.score.total_cmp(&a.score));

    let mut known = Vec::new();
    let mut fresh = Vec::new();
    let mut per_artist: HashMap<String, usize> = HashMap::new();
    for Scored { track, seed, .. } in scored {
        let played = taste.last_played.get(&track.id);
        if !taste.wants(&track) || played.is_some_and(|at| options.now - at < DAY_MS) {
            continue;
        }
        let key = taste.key_of(track.artists.first());
        let count = per_artist.entry(key.clone()).or_default();
        if *count >= options.per_artist {
            continue;
        }
        *count += 1;
        let list = if taste.of_artist(&key) > 0.0 { &mut known } else { &mut fresh };
        list.push(Suggestion { why: why(taste, &track, &key, &seed), track });
    }

    let mut known = known.into_iter().peekable();
    let mut fresh = fresh.into_iter().peekable();
    let mut out: Vec<Suggestion> = Vec::new();
    let mut new_taken = 0.0;
    while out.len() < options.limit {
        let wants_new = new_taken < ((out.len() + 1) as f64 * NEW_SHARE).round();
        let next = if (wants_new && fresh.peek().is_some()) || known.peek().is_none() {
            new_taken += 1.0;
            fresh.next()
        } else {
            known.next()
        };
        match next {
            Some(suggestion) => out.push(suggestion),
            None => break,
        }
    }
    out
}

fn why(taste: &Taste, track: &Track, key: &str, seed: &str) -> String {
    let artist = track.artists.first();
    let name = artist.map_or("", |a| a.name.as_str());
    if taste.of_track(&track.id) > 0.0 {
        "A song you enjoy".into()
    } else if !name.is_empty() && key == artist_key(seed) {
        format!("More from {name}")
    } else if artist.is_some_and(|a| !a.id.is_empty() && taste.picked.contains_key(&a.id)) {
        format!("You picked {name}")
    } else if taste.of_artist(key) > 0.0 {
        format!("You often play {name}")
    } else {
        format!("Fans of {seed} play this")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TrackKind;

    const NOW: i64 = 1_000 * DAY_MS;

    fn song(n: u32, artist: &str) -> Track {
        Track {
            id: TrackId::parse(&format!("video_{n:05}")).unwrap(),
            title: format!("Mock Song {n}"),
            artists: vec![Named { id: format!("UC{artist}"), name: artist.into() }],
            album: None,
            duration_ms: 1000,
            artwork_url: String::new(),
            kind: TrackKind::OfficialAudio,
        }
    }
    fn signal(track: &Track, kind: SignalKind, days_ago: i64) -> Signal<'_> {
        Signal { track_id: &track.id, artists: &track.artists, kind, at: NOW - days_ago * DAY_MS }
    }
    fn offered(track: Track, seed: &str) -> Candidate {
        Candidate { track, seed: seed.into(), points: 1.0 }
    }
    fn ranked(taste: &Taste, candidates: Vec<Candidate>, limit: usize) -> Vec<(String, String)> {
        let options = RankOptions { now: NOW, limit, per_artist: 2 };
        let list = rank(taste, candidates, &options);
        list.into_iter().map(|s| (s.track.title, s.why)).collect()
    }

    #[test]
    fn a_signal_counts_half_as_much_after_a_month() {
        let a = song(1, "A");
        let taste = build_taste(
            [signal(&a, SignalKind::Like, 0), signal(&a, SignalKind::Like, 30)],
            NOW,
            &[],
        );
        assert!((taste.of_track(&a.id) - 4.5).abs() < 1e-9);
        assert!((taste.of_artist("a") - 4.5).abs() < 1e-9);
    }

    #[test]
    fn unwanted_and_just_played_songs_are_left_out() {
        let (disliked, skipped, today, old) =
            (song(1, "A"), song(2, "B"), song(3, "C"), song(4, "D"));
        let taste = build_taste(
            [
                signal(&disliked, SignalKind::Dislike, 0),
                signal(&skipped, SignalKind::Skip, 5),
                signal(&skipped, SignalKind::Skip, 4),
                signal(&today, SignalKind::Ended, 0),
                signal(&old, SignalKind::Ended, 3),
            ],
            NOW,
            &[],
        );
        let all = [&disliked, &skipped, &today, &old].map(|t| offered(t.clone(), "Seed")).to_vec();
        assert_eq!(ranked(&taste, all, 9), [("Mock Song 4".into(), "A song you enjoy".into())]);
    }

    #[test]
    fn two_dislikes_block_an_artist_and_one_does_not() {
        let blocked = [song(1, "A"), song(2, "A")];
        let once = song(3, "B");
        let mut signals: Vec<_> =
            blocked.iter().map(|t| signal(t, SignalKind::Dislike, 0)).collect();
        signals.push(signal(&once, SignalKind::Dislike, 0));
        let taste = build_taste(signals, NOW, &[]);
        let list = ranked(&taste, vec![offered(song(4, "A"), "S"), offered(song(5, "B"), "S")], 9);
        assert_eq!(list, [("Mock Song 5".into(), "Fans of S play this".into())]);
    }

    #[test]
    fn each_artist_gets_two_songs_and_new_artists_get_their_share() {
        let liked = song(90, "Known");
        let taste = build_taste([signal(&liked, SignalKind::Like, 0)], NOW, &[]);
        let mut offers: Vec<_> = (1..=3).map(|n| offered(song(n, "Known"), "Known")).collect();
        offers.extend((4..=6).map(|n| offered(song(n, &format!("New {n}")), "Known")));
        let titles: Vec<_> =
            ranked(&taste, offers, 4).into_iter().map(|(title, _)| title).collect();
        assert_eq!(titles, ["Mock Song 1", "Mock Song 4", "Mock Song 2", "Mock Song 5"]);
    }

    #[test]
    fn a_picked_artist_is_known_by_id_whatever_the_song_calls_them() {
        let picked = [Named { id: "UCMock".into(), name: "模擬 - Mock".into() }];
        let taste = build_taste([], NOW, &picked);
        let list = ranked(&taste, vec![offered(song(1, "Mock"), "Other")], 9);
        assert_eq!(list, [("Mock Song 1".into(), "You picked Mock".into())]);
        let more = ranked(&taste, vec![offered(song(1, "Mock"), "模擬 - Mock")], 9);
        assert_eq!(more[0].1, "More from Mock");
    }

    #[test]
    fn a_partial_listen_counts_more_the_closer_it_came_to_the_end() {
        let weight = |ms, ended, long| play_signal(ms, ended, long).weight();
        assert_eq!(play_signal(29_999, false, 200_000), SignalKind::Skip);
        assert_eq!(weight(40_000, false, 200_000), 0.0);
        assert_eq!(weight(100_000, false, 200_000), 0.0);
        assert!((weight(180_000, false, 200_000) - 0.8).abs() < 1e-9);
        assert_eq!(weight(180_000, true, 200_000), 1.0);
        // Parts heard twice, and a length nobody knows.
        assert_eq!(weight(500_000, false, 200_000), 1.0);
        assert_eq!(weight(500_000, false, 0), 0.0);
    }

    #[test]
    fn one_skip_lowers_a_song_and_two_leave_it_out() {
        let (once, twice, new) = (song(1, "A"), song(2, "B"), song(3, "C"));
        let skips = [(&once, 5), (&twice, 5), (&twice, 4)];
        let taste = build_taste(skips.map(|(t, days)| signal(t, SignalKind::Skip, days)), NOW, &[]);
        let all = [&once, &twice, &new].map(|t| offered(t.clone(), "S")).to_vec();
        let titles: Vec<_> = ranked(&taste, all, 9).into_iter().map(|(title, _)| title).collect();
        assert_eq!(titles, ["Mock Song 3", "Mock Song 1"]);
    }

    #[test]
    fn three_quick_skips_in_a_row_are_a_run() {
        use SignalKind::{Ended, RunSkip, Skip};
        let minute = 60_000;
        let kinds = |plays: &[(i64, SignalKind)]| {
            let mut plays: Vec<_> =
                plays.iter().map(|(at, kind)| (song(1, "A").id, at * minute, *kind)).collect();
            soften_runs(&mut plays);
            plays.into_iter().map(|(_, _, kind)| kind).collect::<Vec<_>>()
        };
        assert_eq!(
            kinds(&[(0, Ended), (4, Skip), (5, Skip), (6, Skip), (7, Ended)]),
            [Ended, RunSkip, RunSkip, RunSkip, Ended]
        );
        assert_eq!(kinds(&[(0, Skip), (1, Skip)]), [Skip, Skip]);
        assert_eq!(
            kinds(&[(0, Skip), (1, Skip), (2, Ended), (6, Skip)]),
            [Skip, Skip, Ended, Skip]
        );
        assert_eq!(kinds(&[(0, Skip), (1, Skip), (60, Skip)]), [Skip, Skip, Skip]);
        assert_eq!(kinds(&[]), []);
    }

    #[test]
    fn a_sources_order_counts_but_the_owners_taste_counts_more() {
        let points: Vec<_> = offers("S", (1..=4).map(|n| song(n, "A")).collect(), 1.0)
            .iter()
            .map(|c| c.points)
            .collect();
        assert_eq!(points, [1.0, 0.875, 0.75, 0.625]);
        assert!(offers("S", vec![], 1.0).is_empty());
        // The top of one list beats the end of another, whichever came in first.
        let mut two = offers("S", vec![song(1, "A"), song(2, "B")], 1.0);
        two.extend(offers("T", vec![song(3, "C")], 1.0));
        let titles = |list: Vec<(String, String)>| -> Vec<String> {
            list.into_iter().map(|(title, _)| title).collect()
        };
        assert_eq!(
            titles(ranked(&Taste::default(), two.clone(), 9)),
            ["Mock Song 1", "Mock Song 3", "Mock Song 2"]
        );
        let liked = song(9, "B");
        let taste = build_taste([signal(&liked, SignalKind::Like, 0)], NOW, &[]);
        assert_eq!(titles(ranked(&taste, two, 9))[0], "Mock Song 2");
    }

    #[test]
    fn a_song_offered_twice_beats_one_offered_once() {
        let offers = vec![
            offered(song(1, "A"), "X"),
            offered(song(2, "B"), "X"),
            offered(song(2, "B"), "Y"),
        ];
        assert_eq!(ranked(&Taste::default(), offers, 9)[0].0, "Mock Song 2");
    }
}

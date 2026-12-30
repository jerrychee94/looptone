//! Suggestions and radios. The owner's signals come from the plays and feedback tables, candidates
//! from YouTube Music, and rank.rs puts them in order.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use futures_util::future::join_all;
use rusqlite::{params, Connection};

use crate::catalog::Catalog;
use crate::db::{now_ms, Db};
use crate::error::Result;
use crate::ladder::swap_query;
use crate::library::{all, list_songs, playlist, track};
use crate::rank::{
    artist_key, build_taste, offers, play_signal, rank, soften_runs, Candidate, RankOptions,
    Signal, SignalKind, Taste,
};
use crate::song_order::SongList;
use crate::taste::Taste as Picks;
use crate::types::{Named, SavedTrack, Suggestion, Track, TrackId, VideoId};

const SUGGESTIONS: usize = 20;
const RADIO_SIZE: usize = 25;
const LIST_SEEDS: usize = 4;
/// This many songs finished before the current one, this lately, reorder what autoplay plays.
const SESSION_SEEDS: usize = 3;
const SESSION_MS: i64 = 2 * 60 * 60 * 1000;
/// A song that an earlier song leads to as well gains this much. The current song's list counts in full.
const SESSION_WEIGHT: f64 = 0.5;

pub struct Recommender {
    db: Arc<Db>,
    catalog: Arc<Catalog>,
    picks: Arc<Picks>,
}

/// Every play and every like, dislike and import, with its song and time.
fn signals(c: &Connection) -> Result<Vec<(TrackId, i64, SignalKind)>> {
    let plays = "SELECT track_id, played_at, ms_listened, ended, duration_ms
                 FROM plays JOIN tracks USING (track_id) ORDER BY played_at";
    let mut signals = all(c, plays, [], |r| {
        Ok((r.get(0)?, r.get(1)?, play_signal(r.get(2)?, r.get(3)?, r.get(4)?)))
    })?;
    soften_runs(&mut signals);
    let feedback =
        "SELECT track_id, at, kind FROM feedback WHERE kind IN ('like', 'dislike', 'import')";
    signals.extend(all(c, feedback, [], |r| {
        let kind = match r.get_ref(2)?.as_str()? {
            "like" => SignalKind::Like,
            "dislike" => SignalKind::Dislike,
            _ => SignalKind::Import,
        };
        Ok((r.get(0)?, r.get(1)?, kind))
    })?);
    Ok(signals)
}

/// The songs finished lately, the latest first, without the `current` one. The owner's own files stay
/// out: their names are not sent to YouTube unasked.
fn session(c: &Connection, current: &TrackId, now: i64) -> Result<Vec<Track>> {
    let sql = "SELECT track_id FROM plays
               WHERE ended = 1 AND played_at > ?1 AND track_id <> ?2 AND track_id NOT LIKE 'local:%'
                 AND track_id NOT IN (SELECT track_id FROM feedback WHERE kind = 'dislike')
               GROUP BY track_id ORDER BY max(played_at) DESC LIMIT ?3";
    let ids: Vec<TrackId> =
        all(c, sql, params![now - SESSION_MS, current, SESSION_SEEDS as i64], |r| r.get(0))?;
    Ok(ids
        .iter()
        .map(|id| track(c, id))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect())
}

/// "Up next" of a song, each led there by its artist.
fn led_by(seed: &Track, songs: Vec<Track>, weight: f64) -> Vec<Candidate> {
    let name = seed
        .artists
        .first()
        .map(|a| &a.name)
        .filter(|name| !name.is_empty())
        .unwrap_or(&seed.title);
    offers(name, songs, weight)
}

impl Recommender {
    pub fn new(db: Arc<Db>, catalog: Arc<Catalog>, picks: Arc<Picks>) -> Recommender {
        Recommender { db, catalog, picks }
    }

    /// The owner's taste as of now. Read fresh each time: it is one quick pass.
    fn listening(&self, now: i64) -> Result<Taste> {
        let picked = self.picks.picks()?.unwrap_or_default().artists;
        let picked: Vec<_> = picked.into_iter().map(|a| Named { id: a.id, name: a.name }).collect();
        self.db.read(|c| {
            let mut artists: HashMap<TrackId, Vec<Named>> = HashMap::new();
            let sql =
                "SELECT track_id, artist_id, name FROM track_artists ORDER BY track_id, position";
            let credit = |r: &rusqlite::Row<'_>| {
                Ok((
                    r.get(0)?,
                    Named { id: r.get::<_, Option<_>>(1)?.unwrap_or_default(), name: r.get(2)? },
                ))
            };
            for (id, artist) in all(c, sql, [], credit)? {
                artists.entry(id).or_default().push(artist);
            }
            let signals = signals(c)?;
            let signals = signals.iter().map(|(id, at, kind)| Signal {
                track_id: id,
                artists: artists.get(id).map_or(&[], Vec::as_slice),
                kind: *kind,
                at: *at,
            });
            Ok(build_taste(signals, now, &picked))
        })
    }

    /// What YouTube Music plays after a song. YouTube doesn't know the user's own files, so for one
    /// of those it is what follows the song a search finds.
    async fn up_next(&self, seed: &Track, weight: f64) -> Result<Vec<Candidate>> {
        let id = match seed.id.video() {
            Some(id) => Some(id),
            None => {
                let found = self.catalog.search_songs(&swap_query(seed)).await?;
                found.first().and_then(|song| song.id.video())
            }
        };
        let Some(id) = id else {
            return Ok(Vec::new());
        };
        Ok(led_by(seed, self.catalog.up_next(&id).await?, weight))
    }

    /// Songs to follow a song: autoplay's suggestions. The songs finished just before it have a say too.
    pub async fn suggestions(&self, id: &VideoId) -> Result<Vec<Suggestion>> {
        let (now, current) = (now_ms(), id.clone().into());
        let (known, earlier) =
            self.db.read(|c| Ok((track(c, &current)?, session(c, &current, now)?)))?;
        // The library mostly knows the song. When it doesn't, both questions go out at once.
        let seed = async {
            match known {
                Some(song) => Ok(Some(song)),
                None => self.catalog.song(id).await,
            }
        };
        let earlier = join_all(earlier.iter().map(|song| self.up_next(song, SESSION_WEIGHT)));
        let (seed, next, earlier) = tokio::join!(seed, self.catalog.up_next(id), earlier);
        let Some(seed) = seed? else {
            return Ok(Vec::new());
        };
        let mut songs = led_by(&seed, next?, 1.0);
        // Earlier songs only reorder this song's list. With songs of their own, a loved artist would
        // keep coming after the owner moved on to another kind of music. One without an answer
        // doesn't matter.
        let offered: HashSet<TrackId> = songs.iter().map(|song| song.track.id.clone()).collect();
        songs.extend(earlier.into_iter().flatten().flatten());
        songs.retain(|song| song.track.id != current && offered.contains(&song.track.id));
        let options = RankOptions { now, limit: SUGGESTIONS, per_artist: 2 };
        Ok(rank(&self.listening(now)?, songs, &options))
    }

    pub async fn artist_radio(&self, id: &str) -> Result<Vec<Suggestion>> {
        let artist = self.catalog.artist(id).await?;
        let name = artist.summary.name;
        let first = artist.top_songs.first().and_then(|song| song.id.video());
        let mut songs = offers(&name, artist.top_songs, 1.0);
        if let Some(first) = first {
            let next = self.catalog.up_next(&first).await.unwrap_or_default();
            songs.extend(offers(&name, next, 1.0));
        }
        let now = now_ms();
        let options = RankOptions { now, limit: RADIO_SIZE, per_artist: 4 };
        Ok(rank(&self.listening(now)?, songs, &options))
    }

    pub async fn playlist_radio(&self, id: &str) -> Result<Vec<Suggestion>> {
        self.radio_from(self.db.read(|c| playlist(c, id))?.tracks).await
    }

    /// The radio of Liked songs, Downloaded or Local files.
    pub async fn list_radio(&self, list: SongList) -> Result<Vec<Suggestion>> {
        self.radio_from(self.db.read(|c| list_songs(c, list))?).await
    }

    /// Home's "For you": what YouTube Music plays after the songs the owner likes best, one song an
    /// artist. Empty until the owner likes or finishes a song.
    pub async fn for_you(&self) -> Result<Vec<Suggestion>> {
        let now = now_ms();
        let taste = self.listening(now)?;
        let mut liked: Vec<_> = taste.tracks.iter().filter(|(_, score)| **score > 0.0).collect();
        liked.sort_by(|a, b| b.1.total_cmp(a.1).then_with(|| a.0.as_str().cmp(b.0.as_str())));
        let seeds = self.db.read(|c| {
            let mut artists = HashSet::new();
            let mut seeds = Vec::new();
            // The owner's own files stay out: their names are not sent to YouTube unasked.
            for (id, _) in liked.iter().filter(|(id, _)| !id.is_local()) {
                if seeds.len() == LIST_SEEDS {
                    break;
                }
                let Some(song) = track(c, id)? else { continue };
                if artists.insert(song.artists.first().map(|a| artist_key(&a.name))) {
                    seeds.push(song);
                }
            }
            Ok(seeds)
        })?;
        self.mix(&seeds, &taste, now).await
    }

    /// Starts from the songs in a list that the owner likes best.
    async fn radio_from(&self, songs: Vec<SavedTrack>) -> Result<Vec<Suggestion>> {
        let now = now_ms();
        let taste = self.listening(now)?;
        let online = songs.iter().any(|s| !s.track.id.is_local());
        let mut seeds: Vec<Track> =
            songs.into_iter().map(|s| s.track).filter(|t| !(online && t.id.is_local())).collect();
        let score = |song: &Track| taste.tracks.get(&song.id).copied().unwrap_or(0.0);
        seeds.sort_by(|a, b| score(b).total_cmp(&score(a)));
        seeds.truncate(LIST_SEEDS);
        self.mix(&seeds, &taste, now).await
    }

    /// What follows each of these songs, ranked together.
    async fn mix(&self, seeds: &[Track], taste: &Taste, now: i64) -> Result<Vec<Suggestion>> {
        let answers = join_all(seeds.iter().map(|seed| self.up_next(seed, 1.0))).await;
        // One song without an answer doesn't matter. When none has one, we are most likely offline.
        let (songs, failed): (Vec<_>, Vec<_>) = answers.into_iter().partition(Result::is_ok);
        if let (true, Some(Err(e))) = (songs.is_empty(), failed.into_iter().next()) {
            return Err(e);
        }
        let songs = songs.into_iter().flatten().flatten().collect();
        Ok(rank(taste, songs, &RankOptions { now, limit: RADIO_SIZE, per_artist: 2 }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{create_playlist, dislike, like, record_play};
    use crate::testing::{fake_youtube, fake_yt_dlp, id, page, song, FakeYoutube};
    use crate::types::PlayReport;

    async fn setup() -> (Recommender, FakeYoutube) {
        let youtube = fake_youtube().await;
        let db = Arc::new(Db::in_memory());
        let catalog = Arc::new(Catalog::new(youtube.client(), fake_yt_dlp().0));
        let picks = Picks::new(db.clone(), catalog.clone());
        (Recommender::new(db, catalog, picks), youtube)
    }

    /// After `song` YouTube Music plays these.
    fn next(youtube: &FakeYoutube, first: &Track, songs: &[Track]) {
        youtube.page(
            "next",
            first.id.as_str(),
            page::queue(&[std::slice::from_ref(first), songs].concat()),
        );
    }

    fn ids(songs: &[Suggestion]) -> Vec<TrackId> {
        songs.iter().map(|s| s.track.id.clone()).collect()
    }

    #[tokio::test]
    async fn suggestions_follow_a_song_and_leave_out_what_the_owner_turned_down() {
        let (recommender, youtube) = setup().await;
        next(&youtube, &song(1, "A"), &[song(2, "B"), song(3, "C"), song(4, "D")]);
        recommender.db.write(|c| dislike(c, &song(3, "C"), now_ms())).unwrap();
        recommender.db.write(|c| like(c, &song(9, "D"), None)).unwrap();
        let found = recommender.suggestions(&id(1).video().unwrap()).await.unwrap();
        // The artist of a liked song comes first.
        assert_eq!(ids(&found), [id(4), id(2)]);
        assert_eq!(found[0].why, "You often play D");
        assert_eq!(found[1].why, "Fans of A play this");
        youtube.page("next", "video_00005", serde_json::json!({}));
        assert_eq!(recommender.suggestions(&id(5).video().unwrap()).await.unwrap(), []);
    }

    /// `song` was played `minutes_ago`, for `ms_listened`.
    fn played(recommender: &Recommender, song: &Track, minutes_ago: i64, ms: i64, ended: bool) {
        let report = PlayReport {
            track: song.clone(),
            played_at: now_ms() - minutes_ago * 60_000,
            ms_listened: ms,
            position_ms: ms,
            ended,
        };
        let id = format!("{}-{minutes_ago}", song.id);
        recommender.db.write(|c| record_play(c, &id, &report)).unwrap();
    }

    #[tokio::test]
    async fn songs_finished_just_before_reorder_the_suggestions() {
        let (recommender, youtube) = setup().await;
        let current = song(1, "A");
        next(&youtube, &current, &[song(10, "X"), song(11, "Y")]);
        // Both finished songs lead to 11 too, and to 12, which the current song does not.
        next(&youtube, &song(2, "B"), &[song(11, "Y"), song(12, "Z"), current.clone()]);
        next(&youtube, &song(3, "C"), &[song(11, "Y"), song(12, "Z")]);
        played(&recommender, &song(2, "B"), 4, 200_000, true);
        played(&recommender, &song(3, "C"), 8, 200_000, true);
        // YouTube has no answer for this one, which must not matter.
        played(&recommender, &song(4, "D"), 12, 200_000, true);
        // These lead nowhere: too long ago, not finished, turned down, and too many.
        for (n, minutes_ago, ended) in [(5, 180, true), (6, 2, false), (7, 3, true), (8, 16, true)]
        {
            let other = song(n, "E");
            next(&youtube, &other, &[song(20 + n, "Wrong")]);
            played(&recommender, &other, minutes_ago, 100_000, ended);
        }
        recommender.db.write(|c| dislike(c, &song(7, "E"), now_ms())).unwrap();
        let found = recommender.suggestions(&id(1).video().unwrap()).await.unwrap();
        assert_eq!(ids(&found), [id(11), id(10)]);
    }

    #[tokio::test]
    async fn another_kind_of_song_is_not_followed_by_more_of_the_last_kind() {
        let (recommender, youtube) = setup().await;
        next(&youtube, &song(1, "A"), &[song(10, "X"), song(11, "Y")]);
        next(&youtube, &song(2, "B"), &[song(12, "Z"), song(13, "W")]);
        recommender.db.write(|c| like(c, &song(2, "B"), None)).unwrap();
        played(&recommender, &song(2, "B"), 4, 200_000, true);
        let found = recommender.suggestions(&id(1).video().unwrap()).await.unwrap();
        assert_eq!(ids(&found), [id(10), id(11)]);
    }

    #[tokio::test]
    async fn for_you_follows_the_best_liked_songs_one_an_artist() {
        let (recommender, youtube) = setup().await;
        assert_eq!(recommender.for_you().await.unwrap(), []);
        next(&youtube, &song(1, "A"), &[song(10, "X")]);
        next(&youtube, &song(2, "A"), &[song(11, "Wrong")]);
        next(&youtube, &song(3, "B"), &[song(12, "Y")]);
        next(&youtube, &song(4, "C"), &[song(13, "Wrong")]);
        let file = Track { id: TrackId::local("0123456789abcdef"), ..song(5, "D") };
        recommender
            .db
            .write(|c| {
                like(c, &file, None)?;
                like(c, &song(1, "A"), None)?;
                dislike(c, &song(4, "C"), now_ms())
            })
            .unwrap();
        // Liked a little less than song 1, by the same artist.
        played(&recommender, &song(2, "A"), 60, 200_000, true);
        played(&recommender, &song(3, "B"), 90, 200_000, true);
        let found = recommender.for_you().await.unwrap();
        assert_eq!(ids(&found), [id(10), id(12)]);
        assert_eq!(found[0].why, "Fans of A play this");
    }

    #[test]
    fn the_owners_own_files_are_not_asked_about_unasked() {
        let db = Arc::new(Db::in_memory());
        let file = Track { id: TrackId::local("0123456789abcdef"), ..song(5, "B") };
        let report = PlayReport {
            track: file,
            played_at: now_ms(),
            ms_listened: 200_000,
            position_ms: 0,
            ended: true,
        };
        db.write(|c| record_play(c, "play", &report)).unwrap();
        assert_eq!(db.read(|c| session(c, &id(1), now_ms())).unwrap(), []);
    }

    #[tokio::test]
    async fn signals_know_how_much_was_heard_and_which_skips_came_in_a_row() {
        let (recommender, _) = setup().await;
        played(&recommender, &song(1, "A"), 60, 180_000, false);
        // Written down out of order: the time of the play counts.
        for minutes_ago in [30, 32, 31] {
            played(&recommender, &song(2, "B"), minutes_ago, 5_000, false);
        }
        played(&recommender, &song(3, "C"), 10, 5_000, false);
        let found = recommender.db.read(signals).unwrap();
        let kinds: Vec<_> = found.into_iter().map(|(id, _, kind)| (id, kind)).collect();
        let run = (id(2), SignalKind::RunSkip);
        assert_eq!(
            kinds,
            [
                (id(1), SignalKind::Play(0.9)),
                run.clone(),
                run.clone(),
                run,
                (id(3), SignalKind::Skip)
            ]
        );
    }

    #[tokio::test]
    async fn an_artists_radio_mixes_their_songs_with_what_follows_them() {
        let (recommender, youtube) = setup().await;
        let top = [song(1, "A"), song(2, "A")].iter().map(page::song_row).collect();
        youtube.page("browse", "\"UCA\"", page::artist("A", top, vec![]));
        next(&youtube, &song(1, "A"), &[song(3, "B")]);
        let mut found = ids(&recommender.artist_radio("UCA").await.unwrap());
        found.sort();
        assert_eq!(found, [id(1), id(2), id(3)]);
        assert!(recommender.artist_radio("not an artist").await.is_err());
    }

    #[tokio::test]
    async fn a_playlists_radio_starts_from_its_best_liked_songs() {
        let (recommender, youtube) = setup().await;
        let songs: Vec<Track> = (1..=6).map(|n| song(n, &format!("Artist {n}"))).collect();
        let made =
            recommender.db.write(|c| create_playlist(c, Some("Mock"), &songs, None, 1)).unwrap();
        recommender.db.write(|c| like(c, &songs[5], None)).unwrap();
        next(&youtube, &songs[5], &[song(20, "New")]);
        // Only the liked song gets an answer from YouTube.
        assert_eq!(ids(&recommender.playlist_radio(&made.summary.id).await.unwrap()), [id(20)]);
        youtube.tube().answers.clear();
        assert!(recommender.playlist_radio(&made.summary.id).await.is_err());
        assert!(recommender.playlist_radio("none").await.is_err());
    }

    #[tokio::test]
    async fn liked_songs_and_the_owners_own_files_start_a_radio_too() {
        let (recommender, youtube) = setup().await;
        let radio = |list| recommender.list_radio(list);
        assert_eq!(radio(SongList::Liked).await.unwrap(), []);
        recommender.db.write(|c| like(c, &song(1, "A"), None)).unwrap();
        next(&youtube, &song(1, "A"), &[song(20, "New")]);
        assert_eq!(ids(&radio(SongList::Liked).await.unwrap()), [id(20)]);
        // A file has no "up next" of its own: the same song on YouTube Music has.
        let file = Track { id: TrackId::local("0123456789abcdef"), ..song(5, "B") };
        let files = [file];
        let made = recommender.db.write(|c| create_playlist(c, None, &files, None, 1)).unwrap();
        youtube.page("search", "B Mock Song 5", page::search(vec![page::song_row(&song(6, "B"))]));
        next(&youtube, &song(6, "B"), &[song(30, "Other")]);
        assert_eq!(ids(&recommender.playlist_radio(&made.summary.id).await.unwrap()), [id(30)]);
    }
}

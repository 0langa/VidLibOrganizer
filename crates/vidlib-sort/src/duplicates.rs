//! Finding duplicates. Length picks the candidates, the picture decides. Size can't: a
//! re-encoded copy has another size. It only counts where there is no picture to compare.

use crate::names::{name_of, natural, Natural};
use crate::video::{Id, Step, Still, Video, Watch};
use crate::{Library, Result};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;

pub type Pair = (usize, usize);

/// Which videos match, and what you decided about them in earlier runs.
#[derive(Default)]
pub struct Duplicates {
    /// A video -> those it was ever set aside with.
    pub partners: HashMap<Id, HashSet<Id>>,
    /// A video -> those it was last set aside with.
    pub last_set: HashMap<Id, HashSet<Id>>,
    pub matches: Vec<Pair>,
    /// The matches that are safe to delete without you looking.
    sure: Vec<Pair>,
}

/// Videos that look the same, best copy first.
pub struct Set {
    pub videos: Vec<usize>,
    /// Those that can go without you looking at them.
    pub extras: Vec<usize>,
}

/// Pairs from the same folder with about the same length: up to 5% off, at most 1 second.
fn for_candidates(
    videos: &[Video],
    pools: &[Vec<usize>],
    watch: &Watch,
    mut work: impl FnMut(usize, usize),
) -> Result<()> {
    for pool in pools {
        let mut pool: Vec<usize> = pool.clone();
        pool.retain(|&v| videos[v].length() > 0.0);
        pool.sort_by(|&a, &b| videos[a].length().total_cmp(&videos[b].length()));
        for (index, &a) in pool.iter().enumerate() {
            watch.check()?;
            let length = videos[a].length();
            let limit = length + (length * 0.05).min(1.0);
            for &b in &pool[index + 1..] {
                if videos[b].length() > limit {
                    break;
                }
                work(a, b);
            }
        }
    }
    Ok(())
}

/// 40 to 80% into the video.
fn first_time(a: &Video, b: &Video) -> f64 {
    4.0 * a.step.max(b.step)
}

/// Always at least 4.
fn all_times(a: &Video, b: &Video) -> Vec<f64> {
    let (step, end) = (a.step.max(b.step), a.length().min(b.length()));
    let times = (1..10).map(|n| f64::from(n) * step);
    times.take_while(|time| *time < end).collect()
}

type Stills = Vec<(Arc<Still>, Arc<Still>)>;

/// The stills that both videos have from the same moments.
fn shared_stills(a: &Video, b: &Video, times: &[f64]) -> Stills {
    let both = |time: &f64| Some((a.still(*time)?, b.still(*time)?));
    times.iter().filter_map(both).collect()
}

fn look_same(a: &Video, b: &Video, times: &[f64], slack: f64) -> bool {
    let shared = shared_stills(a, b, times);
    if shared.is_empty() {
        return a.size == b.size;
    }
    // With five or more stills, one may differ: a cut can fall right on it.
    let different = shared.iter().filter(|(a, b)| !a.is_same(b, slack));
    different.count() <= shared.len() / 5
}

/// All pairs of videos that look the same.
pub fn find_matches(videos: &[Video], pools: &[Vec<usize>], watch: &Watch) -> Result<Vec<Pair>> {
    let grab = |step: Step, wanted: Vec<(usize, f64)>| {
        watch.in_parallel(step, &wanted, |&(v, time)| {
            videos[v].grab_still(time, watch);
        })
    };

    // One still rules out most pairs. Only the rest are worth a closer look.
    let mut seen = HashSet::new();
    let mut first = Vec::new();
    for_candidates(videos, pools, watch, |a, b| {
        let time = first_time(&videos[a], &videos[b]);
        first.extend([a, b].map(|v| (v, time)).into_iter().filter(|(v, time)| {
            seen.insert((*v, time.to_bits())) // each one once
        }));
    })?;
    grab(Step::Comparing, first)?;
    let mut close = Vec::new();
    for_candidates(videos, pools, watch, |a, b| {
        let (x, y) = (&videos[a], &videos[b]);
        if look_same(x, y, &[first_time(x, y)], 2.0) {
            close.push((a, b));
        }
    })?;

    let mut more = Vec::new();
    for &(a, b) in &close {
        for time in all_times(&videos[a], &videos[b]) {
            more.extend([a, b].map(|v| (v, time)).into_iter().filter(|(v, time)| {
                seen.insert((*v, time.to_bits())) // each one once
            }));
        }
    }
    grab(Step::DoubleChecking, more)?;
    close.retain(|&(a, b)| {
        let (a, b) = (&videos[a], &videos[b]);
        look_same(a, b, &all_times(a, b), 1.0)
    });

    // Nothing readable at all: go by exact size.
    for pool in pools {
        let unreadable = |v: &usize| videos[*v].length() == 0.0 && videos[*v].size > 0;
        let unreadable: Vec<usize> = pool.iter().copied().filter(unreadable).collect();
        for (index, &a) in unreadable.iter().enumerate() {
            let twins = unreadable[index + 1..].iter().copied();
            close.extend(
                twins
                    .filter(|&b| videos[a].size == videos[b].size)
                    .map(|b| (a, b)),
            );
        }
    }
    Ok(close)
}

/// A few bytes from the start, middle and end of the file.
fn samples(video: &Video) -> io::Result<Vec<u8>> {
    const LENGTH: u64 = 65536;
    let mut file = File::open(&video.path)?;
    let mut bytes = Vec::new();
    for position in [0, video.size / 2, video.size.saturating_sub(LENGTH)] {
        file.seek(SeekFrom::Start(position))?;
        (&mut file).take(LENGTH).read_to_end(&mut bytes)?;
    }
    Ok(bytes)
}

fn median(mut numbers: Vec<f64>) -> f64 {
    numbers.sort_by(f64::total_cmp);
    let middle = numbers.len() / 2;
    if numbers.len() % 2 == 1 {
        numbers[middle]
    } else {
        (numbers[middle - 1] + numbers[middle]) / 2.0
    }
}

/// Whether a match is safe enough to delete one of the two without you looking.
///
/// Two recordings of the same barely changing scene look the same at any moment. Real copies
/// match clearly better at the same moment than at different ones.
fn is_sure(a: &Video, b: &Video, watch: &Watch) -> bool {
    if a.size == b.size {
        // Different content with the same size comes from cameras, not from copying.
        return matches!((samples(a), samples(b)), (Ok(a), Ok(b)) if a == b);
    }
    if a.length() == 0.0 || b.length() == 0.0 {
        return false;
    }
    let times = all_times(a, b);
    let stills = shared_stills(a, b, &times);
    // A copy that was cut off still says how long it should be, but has no pictures at the end.
    if stills.len() < 3 || stills.len() < times.len() {
        return false;
    }
    let same_moment = stills.iter().map(|(a, b)| a.difference(b)).collect();
    let next = stills.iter().zip(&stills[1..]);
    let other_moment = median(next.map(|((a, _), (_, b))| a.difference(b)).collect());
    other_moment > 0.3
        && median(same_moment) < other_moment / 2.0
        && sound_matches(a, b, &times, watch)
}

/// Two versions of a film can have the same pictures, but another language or a narrator.
fn sound_matches(a: &Video, b: &Video, times: &[f64], watch: &Watch) -> bool {
    if !(a.found.has_audio && b.found.has_audio) {
        return true; // the one with sound stays
    }
    let moments = [times[1], times[times.len() - 2]];
    moments.iter().all(|&second| {
        let loudness = |video: &Video| video.loudness(second, watch);
        matches!((loudness(a), loudness(b)), (Some(a), Some(b)) if same_sound(&a, &b))
    })
}

/// Whether two pieces of sound get louder and quieter in the same way. One may be up to 0.3 s
/// later than the other.
fn same_sound(a: &[f64], b: &[f64]) -> bool {
    (-3..=3).any(|shift| correlation(a, b, shift) > 0.95)
}

fn correlation(a: &[f64], b: &[f64], shift: i32) -> f64 {
    let pairs: Vec<(f64, f64)> = (0..a.len())
        .filter_map(|i| Some((a[i], *b.get(usize::try_from(i as i32 + shift).ok()?)?)))
        .collect();
    let count = pairs.len() as f64;
    if count < 20.0 {
        return 0.0;
    }
    let (mean_a, mean_b) = pairs
        .iter()
        .fold((0.0, 0.0), |(x, y), (a, b)| (x + a, y + b));
    let (mean_a, mean_b) = (mean_a / count, mean_b / count);
    let (mut both, mut only_a, mut only_b) = (0.0, 0.0, 0.0);
    for (a, b) in &pairs {
        both += (a - mean_a) * (b - mean_b);
        only_a += (a - mean_a).powi(2);
        only_b += (b - mean_b).powi(2);
    }
    if only_a < 1e-6 || only_b < 1e-6 {
        // Silence, or a steady hum: the same if it is about as loud.
        let steady = only_a < 1e-6 && only_b < 1e-6;
        return if steady && (mean_a - mean_b).abs() < 0.5 {
            1.0
        } else {
            0.0
        };
    }
    both / (only_a * only_b).sqrt()
}

impl Library {
    /// A video that is the last one left of its set goes back to its folder. Unless you already
    /// took its partner back yourself: then this is the one you didn't want.
    pub(crate) fn update_waiting(&mut self) {
        for (_, home) in &self.homes {
            let mut left = HashMap::new();
            let mut here = HashSet::new();
            for video in home.iter().map(|&v| &self.videos[v]).filter(|v| !v.gone) {
                *left.entry(video.set.clone()).or_insert(0) += 1;
                if !video.aside {
                    here.insert(video.id);
                }
            }
            for &v in home {
                let video = &mut self.videos[v];
                let is_last = video.set.is_some() && left.get(&video.set) == Some(&1);
                let taken_back = self.duplicates.last_set.get(&video.id);
                let taken_back = taken_back.is_some_and(|set| !set.is_disjoint(&here));
                video.waiting = video.aside && !video.kept && !(is_last && !taken_back);
            }
        }
    }

    pub fn any_waiting(&self) -> bool {
        self.videos.iter().any(|video| video.waiting && !video.gone)
    }

    /// Matches still to be dealt with. Videos that were set aside together and are both back
    /// among the normal ones don't count: you looked at them and kept both.
    fn open_matches(&self) -> impl Iterator<Item = Pair> + '_ {
        self.duplicates.matches.iter().copied().filter(|&(a, b)| {
            let (a, b) = (&self.videos[a], &self.videos[b]);
            let partners = self.duplicates.partners.get(&a.id);
            let both_kept = partners.is_some_and(|partners| partners.contains(&b.id));
            !a.gone && !b.gone && (a.waiting || b.waiting || !both_kept)
        })
    }

    fn best_first(&self, v: usize) -> impl Ord {
        let video = &self.videos[v];
        // You kept it after checking.
        let picked = self.duplicates.partners.contains_key(&video.id) && !video.waiting;
        let name: Natural = natural(&name_of(&video.path));
        (!picked, self.quality(v), name)
    }

    /// Sound first, then resolution, then size. Smaller is better.
    fn quality(&self, v: usize) -> impl Ord {
        let video = &self.videos[v];
        let sound = !video.found.has_audio;
        (sound, Reverse(video.resolution()), Reverse(video.size))
    }

    /// Join everything that is connected by these pairs, best copy first.
    fn join(&self, pairs: impl Iterator<Item = Pair>) -> Vec<Vec<usize>> {
        let mut sets: Vec<Vec<usize>> = Vec::new();
        let mut set_of: HashMap<usize, usize> = HashMap::new();
        for (a, b) in pairs {
            let [first, second] = [a, b].map(|v| {
                *set_of.entry(v).or_insert_with(|| {
                    sets.push(vec![v]);
                    sets.len() - 1
                })
            });
            if first != second {
                let other = std::mem::take(&mut sets[second]);
                for &v in &other {
                    set_of.insert(v, first);
                }
                sets[first].extend(other);
            }
        }
        sets.retain(|set| !set.is_empty());
        for set in &mut sets {
            set.sort_by_cached_key(|&v| self.best_first(v));
        }
        sets
    }

    /// Videos to set aside for checking.
    pub(crate) fn sets_to_move(&self) -> Vec<Vec<usize>> {
        let waiting = |v: usize| self.videos[v].waiting;
        self.join(
            self.open_matches()
                .filter(|&(a, b)| !waiting(a) && !waiting(b)),
        )
    }

    /// Find out which matches are safe to delete without you looking.
    pub fn make_sure(&mut self, watch: &Watch) -> Result<()> {
        let open: Vec<Pair> = self.open_matches().collect();
        let sure = watch.in_parallel(Step::MakingSure, &open, |&(a, b)| {
            is_sure(&self.videos[a], &self.videos[b], watch)
        })?;
        let sure = open.into_iter().zip(sure).filter(|(_, sure)| *sure);
        self.duplicates.sure = sure.map(|(pair, _)| pair).collect();
        Ok(())
    }

    /// (video to delete, better copy that stays) for every sure match.
    pub fn extras(&self) -> Vec<Pair> {
        let mut copies: HashMap<usize, Vec<usize>> = HashMap::new();
        for &(a, b) in &self.duplicates.sure {
            copies.entry(a).or_default().push(b);
            copies.entry(b).or_default().push(a);
        }
        let mut order: Vec<usize> = copies.keys().copied().collect();
        order.sort();
        order.sort_by_cached_key(|&v| self.best_first(v));
        let mut extras = Vec::new();
        let mut is_extra = HashSet::new();
        for video in order {
            if !is_extra.contains(&video) {
                // It stays, so everything matching it can go. Unless it only stays because you
                // kept it once, and the other one is better: then you should have a look.
                let worse = |c: &&usize| self.quality(**c) >= self.quality(video);
                let copies = copies[&video].iter().filter(worse);
                extras.extend(copies.filter(|&&c| is_extra.insert(c)).map(|&c| (c, video)));
            }
        }
        extras
    }

    /// All duplicates, also the ones that are set aside already, for choosing one by one.
    pub fn sets(&self) -> Vec<Set> {
        let mut aside: HashMap<_, usize> = HashMap::new();
        let mut pairs: Vec<Pair> = self.open_matches().collect();
        for (v, video) in self.videos.iter().enumerate() {
            if let (true, false, Some(set)) = (video.waiting, video.gone, &video.set) {
                let first = *aside.entry(set).or_insert(v);
                if first != v {
                    pairs.push((first, v));
                }
            }
        }
        let extras: HashSet<usize> = self.extras().into_iter().map(|(extra, _)| extra).collect();
        let sets = self.join(pairs.into_iter()).into_iter();
        sets.map(|videos| Set {
            extras: videos
                .iter()
                .copied()
                .filter(|v| extras.contains(v))
                .collect(),
            videos,
        })
        .collect()
    }

    /// Up to `count` moments that all these videos have, spread over their length.
    pub fn moments(&self, videos: &[usize], count: usize) -> Vec<f64> {
        let lengths = videos.iter().map(|&v| self.videos[v].length());
        let end = lengths.min_by(f64::total_cmp).unwrap_or(0.0);
        if end <= 0.0 {
            return Vec::new();
        }
        let part = end / (count + 1) as f64;
        (1..=count)
            .map(|n| (n as f64 * part * 10.0).round() / 10.0)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sound() {
        let wave: Vec<f64> = (0..60)
            .map(|n| (f64::from(n) / 3.0).sin() * 2.0 + 5.0)
            .collect();
        let later: Vec<f64> = [5.0, 5.0].into_iter().chain(wave.iter().copied()).collect();
        let louder: Vec<f64> = wave.iter().map(|level| level + 1.0).collect();
        let talk: Vec<f64> = wave
            .iter()
            .enumerate()
            .map(|(n, level)| level + (n % 7) as f64)
            .collect();
        assert!(same_sound(&wave, &later) && same_sound(&wave, &louder));
        assert!(!same_sound(&wave, &talk));
        assert!(same_sound(&[3.0; 60], &[3.2; 60]) && !same_sound(&[3.0; 60], &wave));
    }

    #[test]
    fn medians() {
        assert_eq!(median(vec![3.0, 1.0, 2.0]), 2.0);
        assert_eq!(median(vec![4.0, 1.0, 2.0, 3.0]), 2.5);
    }
}

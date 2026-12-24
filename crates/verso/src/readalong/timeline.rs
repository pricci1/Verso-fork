//! KOReadalong's half-open clip lookup and book progress over audio extents.

use super::overlays::Clip;
use anyhow::{Result, ensure};
use std::collections::HashMap;

#[derive(Debug)]
struct Resource {
    clips: Vec<usize>,
    begin: f64,
    end: f64,
    offset: f64,
}

#[derive(Debug)]
pub struct Timeline {
    pub(crate) clips: Vec<Clip>,
    by_path: HashMap<String, usize>,
    resources: Vec<Resource>,
    chapters: HashMap<usize, usize>,
    duration: f64,
    /// For each clip, the first clip of its passage and the passage's audio end.
    passages: Vec<(usize, f64)>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct BookProgress {
    pub elapsed: Option<f64>,
    pub duration: f64,
    pub chapter: Option<usize>,
    pub chapter_count: usize,
}

impl Timeline {
    pub fn new(clips: Vec<Clip>) -> Result<Self> {
        let mut by_path = HashMap::new();
        let mut resources = Vec::new();
        let mut chapters = HashMap::new();
        for (i, clip) in clips.iter().enumerate() {
            ensure!(
                !clip.audio_path.is_empty()
                    && clip.clip_begin.is_finite()
                    && clip.clip_end.is_finite()
                    && clip.clip_end > clip.clip_begin,
                "invalid bounds or audio path at clip {i}"
            );
            let index = *by_path.entry(clip.audio_path.clone()).or_insert_with(|| {
                resources.push(Resource { clips: Vec::new(), begin: clip.clip_begin, end: clip.clip_end, offset: 0.0 });
                resources.len() - 1
            });
            let resource = &mut resources[index];
            ensure!(
                resource.clips.last().is_none_or(|&last| clips[last].clip_begin <= clip.clip_begin),
                "non-monotonic audio clock at clip {i}"
            );
            resource.clips.push(i);
            resource.end = resource.end.max(clip.clip_end);
            let ordinal = chapters.len() + 1;
            chapters.entry(clip.spine_index).or_insert(ordinal);
        }
        // Adjacent clips can split the audio of one text target: progress is
        // estimated over their whole contiguous span.
        let mut passages: Vec<(usize, f64)> = Vec::with_capacity(clips.len());
        for (i, clip) in clips.iter().enumerate() {
            let continues = i.checked_sub(1).map(|p| &clips[p]).is_some_and(|previous| {
                same_target(previous, clip)
                    && previous.audio_path == clip.audio_path
                    && previous.clip_end == clip.clip_begin
            });
            let first = if continues { passages[i - 1].0 } else { i };
            passages.push((first, clip.clip_end));
            for passage in &mut passages[first..] {
                passage.1 = clip.clip_end;
            }
        }
        let mut duration = 0.0;
        for resource in &mut resources {
            resource.offset = duration;
            duration += resource.end - resource.begin;
        }
        Ok(Self { clips, by_path, resources, chapters, duration, passages })
    }

    pub fn is_empty(&self) -> bool {
        self.clips.is_empty()
    }

    pub fn lookup(&self, path: &str, position: f64) -> Option<&Clip> {
        Some(&self.clips[self.index_at(path, position)?])
    }

    /// The index of the clip playing at `position` of an audio resource.
    pub fn index_at(&self, path: &str, position: f64) -> Option<usize> {
        let resource = &self.resources[*self.by_path.get(path)?];
        let i = resource.clips.partition_point(|&i| self.clips[i].clip_begin <= position);
        let index = resource.clips[i.checked_sub(1)?];
        (position < self.clips[index].clip_end).then_some(index)
    }

    /// The first clip of the passage `index` belongs to: consecutive clips of
    /// one text target over one stretch of audio.
    pub fn passage(&self, index: usize) -> usize {
        self.passages[index].0
    }

    /// The audio the passage of `index` covers.
    #[allow(dead_code)] // For page crossings, in the next commit.
    pub fn passage_span(&self, index: usize) -> (f64, f64) {
        let (first, end) = self.passages[index];
        (self.clips[first].clip_begin, end)
    }

    /// The next distinct target in the same XHTML, which bounds this
    /// passage's text.
    #[allow(dead_code)] // The reader resolves passages in the next commit.
    pub fn next_target(&self, index: usize) -> Option<&Clip> {
        let clip = &self.clips[index];
        self.clips[index + 1..]
            .iter()
            .take_while(|c| c.spine_index == clip.spine_index && c.text_path == clip.text_path)
            .find(|c| c.text_fragment != clip.text_fragment)
    }

    /// Resource extents include gaps, but exclude unreferenced leading and trailing audio.
    pub fn book_progress(&self, path: &str, position: f64) -> BookProgress {
        let elapsed = self.by_path.get(path).filter(|_| position.is_finite()).map(|&i| {
            let r = &self.resources[i];
            r.offset + (position.clamp(r.begin, r.end) - r.begin)
        });
        BookProgress {
            elapsed,
            duration: self.duration,
            chapter: self.lookup(path, position).map(|clip| self.chapters[&clip.spine_index]),
            chapter_count: self.chapters.len(),
        }
    }
}

fn same_target(a: &Clip, b: &Clip) -> bool {
    a.spine_index == b.spine_index && a.text_path == b.text_path && a.text_fragment == b.text_fragment
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(audio: &str, begin: f64, end: f64, spine: usize) -> Clip {
        Clip {
            audio_path: audio.into(),
            clip_begin: begin,
            clip_end: end,
            spine_index: spine,
            text_path: "chapter.xhtml".into(),
            text_fragment: "line".into(),
        }
    }

    #[test]
    fn looks_up_half_open_intervals_within_each_resource() {
        let timeline = Timeline::new(vec![
            clip("a", 2.0, 5.0, 1),
            clip("a", 5.0, 7.0, 2),
            clip("a", 8.0, 12.0, 2),
            clip("b", 0.0, 4.0, 3),
        ])
        .unwrap();
        assert_eq!(timeline.lookup("a", 4.999).unwrap().spine_index, 1);
        assert_eq!(timeline.lookup("a", 5.0).unwrap().spine_index, 2);
        assert_eq!(timeline.lookup("a", 7.0), None);
        assert_eq!(timeline.lookup("a", 12.0), None);
        assert_eq!(timeline.lookup("missing", 5.0), None);
        assert_eq!(timeline.lookup("b", 0.0).unwrap().spine_index, 3);
    }

    #[test]
    fn rejects_backwards_clocks_even_across_a_resource_handoff() {
        let error =
            Timeline::new(vec![clip("a", 3.0, 5.0, 1), clip("b", 0.0, 2.0, 2), clip("a", 2.0, 6.0, 3)]).unwrap_err();
        assert!(error.to_string().contains("non-monotonic"));
    }

    #[test]
    fn passages_join_contiguous_clips_of_one_target_and_stop_at_the_next() {
        let named = |fragment: &str, begin, end| Clip { text_fragment: fragment.into(), ..clip("a", begin, end, 1) };
        let timeline = Timeline::new(vec![
            named("one", 0.0, 1.0),
            named("one", 1.0, 3.0),
            // A gap starts a new span for the same target.
            named("one", 4.0, 5.0),
            named("two", 5.0, 6.0),
        ])
        .unwrap();
        assert_eq!([0, 1, 2, 3].map(|i| timeline.passage(i)), [0, 0, 2, 3]);
        assert_eq!(timeline.passage_span(0), (0.0, 3.0));
        assert_eq!(timeline.passage_span(1), (0.0, 3.0));
        assert_eq!(timeline.passage_span(2), (4.0, 5.0));
        assert_eq!(timeline.next_target(0).unwrap().text_fragment, "two");
        assert_eq!(timeline.next_target(3), None);
    }

    #[test]
    fn progress_counts_resource_extents_in_first_appearance_order() {
        let timeline = Timeline::new(vec![
            clip("z", 11.0, 14.0, 3),
            clip("z", 14.0, 18.0, 3),
            clip("z", 23.0, 31.0, 5),
            clip("a", 7.0, 9.0, 7),
            clip("a", 9.0, 12.0, 8),
        ])
        .unwrap();
        assert_eq!(
            timeline.book_progress("a", 10.0),
            BookProgress { elapsed: Some(23.0), duration: 25.0, chapter: Some(4), chapter_count: 4 }
        );
        assert_eq!(
            timeline.book_progress("z", 20.0),
            BookProgress { elapsed: Some(9.0), duration: 25.0, chapter: None, chapter_count: 4 }
        );
        assert_eq!(timeline.book_progress("z", 0.0).elapsed, Some(0.0));
        assert_eq!(timeline.book_progress("z", 50.0).elapsed, Some(20.0));
        assert_eq!(timeline.book_progress("a", 7.0).elapsed, Some(20.0));
        assert_eq!(timeline.book_progress("missing", 10.0).elapsed, None);
        for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(timeline.book_progress("a", invalid).elapsed, None);
        }
    }
}

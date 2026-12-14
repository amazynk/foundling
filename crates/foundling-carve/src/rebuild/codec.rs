//! The video codecs a movie can be rebuilt for, behind one face: how to
//! learn from the reference's pictures, where a picture could start, and
//! the picture at a place, checked.

use super::reference::{RefTrack, child};
use super::video::{self, Au, Coding, NoAu, Params, State, VideoCodec};
use super::{RebuildError, av1, mjpeg, prores};
use crate::Reader;

/// Whether the layout's next stretch starts at a place (the video being in
/// a state): if so, the later places it explains.
pub(crate) type Stretch<'a> = dyn Fn(u64, &State) -> Option<Vec<u64>> + 'a;

/// What may follow a picture, for pictures that don't always say where
/// they end (AV1 temporal units whose last OBU has no size field): another
/// picture, the layout's next stretch (sound, a stepped-over track), or
/// only the end of the data.
pub(crate) struct Follow<'a> {
    /// Another picture may follow directly.
    pub picture: bool,
    /// Whether the layout's next stretch could start at a place and check
    /// out, the video being in the given state after this picture; if so,
    /// the later places it explains (its sound frames' starts), which
    /// aren't other places it could start.
    pub stretch: Option<&'a Stretch<'a>>,
    /// What may follow the picture after this one, when one may.
    pub then: Option<&'a Follow<'a>>,
    /// The end of the data is where the data really ends (a sample's end,
    /// an `mdat` whose size was written), not where a recording may have
    /// been cut short.
    pub end_known: bool,
}

impl Follow<'_> {
    /// Nothing but the end of the data, which is known.
    pub(crate) const END: Follow<'static> = Follow { picture: false, stretch: None, then: None, end_known: true };
}

/// How the video's pictures are split and checked.
#[derive(Debug, Clone)]
pub(crate) enum Pics {
    /// H.264 or HEVC: length-prefixed NAL units.
    Nal {
        params: Params,
        learned: video::Learned,
    },
    Mjpeg(mjpeg::Learned),
    ProRes(prores::Learned),
    Av1(av1::Learned),
}

/// What a video track's sample entry says the codec is.
pub(crate) enum Entry {
    Nal(Params),
    Mjpeg,
    /// Motion-JPEG format B.
    MjpegB,
    ProRes,
    Av1(Vec<u8>),
    /// A codec that can't be rebuilt.
    Other,
}

/// Visual sample entry fields before its child boxes.
const VISUAL: usize = 78;

pub(crate) fn entry(t: &RefTrack) -> Entry {
    let some = |p: Option<Params>| p.map_or(Entry::Other, Entry::Nal);
    match &t.format {
        b"avc1" | b"avc3" => some(child(&t.entry, VISUAL, b"avcC").and_then(|c| Params::from_avcc(&c))),
        b"hvc1" | b"hev1" => some(child(&t.entry, VISUAL, b"hvcC").and_then(|c| Params::from_hvcc(&c))),
        b"jpeg" | b"mjpa" | b"AVDJ" | b"dmb1" => Entry::Mjpeg,
        b"mjpb" => Entry::MjpegB,
        b"apch" | b"apcn" | b"apcs" | b"apco" | b"ap4h" | b"ap4x" => Entry::ProRes,
        b"av01" => child(&t.entry, VISUAL, b"av1C").map_or(Entry::Other, Entry::Av1),
        _ => Entry::Other,
    }
}

impl Pics {
    /// Learn from the reference's samples (offset, size, in decode order),
    /// then check that splitting them again gives back exactly those
    /// samples.
    pub(crate) fn learn(r: &Reader<'_>, e: Entry, samples: &[(u64, u64)]) -> Result<Self, RebuildError> {
        let unsupported = RebuildError::ReferenceUnsupported;
        let pics = match e {
            Entry::Nal(params) => {
                // `video::learn` checks the split itself.
                let learned = video::learn(r, samples, &params).ok_or(unsupported)?;
                return Ok(Self::Nal { params, learned });
            }
            Entry::Mjpeg => Self::Mjpeg(mjpeg::learn(r, samples).ok_or(unsupported)?),
            Entry::MjpegB => Self::Mjpeg(mjpeg::learn_b(r, samples).ok_or(unsupported)?),
            Entry::ProRes => Self::ProRes(prores::learn(r, samples).ok_or(unsupported)?),
            Entry::Av1(c) => Self::Av1(av1::learn(r, samples, &c).ok_or(unsupported)?),
            Entry::Other => return Err(RebuildError::ReferenceCodec),
        };
        // A sample whose end its pictures don't say ends where the sample does.
        let own_end = matches!(&pics, Self::Av1(l) if l.unsized_last);
        let mut st = State::default();
        for (i, &(at, size)) in samples.iter().enumerate() {
            let end = match samples.get(i + 1) {
                Some(&(n, ns)) if n == at + size && !own_end => n + ns,
                _ => at + size,
            };
            let (au, next) =
                pics.picture(r, at, end, &st, &Follow::END).map_err(|_| RebuildError::ReferenceUnsupported)?;
            if au.size != size {
                return Err(RebuildError::ReferenceUnsupported);
            }
            st = next;
        }
        Ok(pics)
    }

    pub(crate) fn codec(&self) -> VideoCodec {
        match self {
            Self::Nal { params, .. } => params.codec.public(),
            Self::Mjpeg(_) => VideoCodec::Mjpeg,
            Self::ProRes(_) => VideoCodec::ProRes,
            Self::Av1(_) => VideoCodec::Av1,
        }
    }

    /// The largest picture of the reference.
    pub(crate) fn max_au(&self) -> u64 {
        match self {
            Self::Nal { learned, .. } => learned.max_au,
            Self::Mjpeg(l) => l.max_au,
            Self::ProRes(l) => l.max_au,
            Self::Av1(l) => l.max_au,
        }
    }

    /// The picture at `at`, reading no further than `end`; `follow` says
    /// what may come after it (only used when the picture doesn't say
    /// where it ends).
    pub(crate) fn picture(
        &self,
        r: &Reader<'_>,
        at: u64,
        end: u64,
        st: &State,
        follow: &Follow<'_>,
    ) -> Result<(Au, State), NoAu> {
        match self {
            Self::Nal { params, learned } => video::picture(r, at, end, params, learned, st),
            Self::Mjpeg(l) => mjpeg::picture(r, at, end, l, st),
            Self::ProRes(l) => prores::picture(r, at, end, l, st),
            Self::Av1(l) => av1::picture(r, at, end, l, st, follow),
        }
    }

    /// Whether a picture starts at `q` that checks out as far as it can be
    /// read without knowing where it ends.
    pub(crate) fn starts(&self, r: &Reader<'_>, q: u64, end: u64, st: &State) -> bool {
        match self {
            Self::Av1(l) => av1::starts(r, q, end, l, st),
            _ => self.picture(r, q, end, st, &Follow::END).is_ok(),
        }
    }

    /// A cheap first look: could a picture start at `q` (data ends at `de`)?
    pub(crate) fn quick(&self, r: &Reader<'_>, q: u64, de: u64) -> bool {
        match self {
            Self::Nal { params, learned } => {
                let ls = usize::from(params.len_size);
                // Five bytes cover the longest length field and the header byte.
                let mut h = [0u8; 5];
                if !r.read(q, &mut h[..ls + 1]) {
                    return false;
                }
                let n = h[..ls].iter().fold(0u64, |a, &b| (a << 8) | u64::from(b));
                let b0 = h[ls];
                let ty = match params.codec {
                    Coding::H264 => b0 & 0x1F,
                    Coding::Hevc => (b0 >> 1) & 0x3F,
                };
                b0 & 0x80 == 0 && n >= 1 && n <= de - q && learned.first_types & (1u64 << ty) != 0
            }
            Self::Mjpeg(l) => mjpeg::quick_learned(r, q, l),
            Self::ProRes(_) => prores::quick(r, q),
            Self::Av1(l) => av1::quick(r, q, l),
        }
    }
}

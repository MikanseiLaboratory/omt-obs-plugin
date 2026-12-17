//! Audio-only OMT sender filter.
//!
//! This is registered separately from the video-capable filter so OBS exposes
//! it in the Audio Filters list and does not route it through video rendering.

use std::borrow::Cow;
use std::ffi::CStr;

use log::{info, warn};
use obs_wrapper::data::DataObj;
use obs_wrapper::obs_string;
use obs_wrapper::obs_sys::{
    obs_audio_info, obs_filter_get_parent, obs_get_audio_info, obs_source_get_name, obs_source_t,
    speaker_layout, speaker_layout_SPEAKERS_2POINT1, speaker_layout_SPEAKERS_4POINT0,
    speaker_layout_SPEAKERS_4POINT1, speaker_layout_SPEAKERS_5POINT1,
    speaker_layout_SPEAKERS_7POINT1, speaker_layout_SPEAKERS_MONO,
};
use obs_wrapper::prelude::*;
use obs_wrapper::properties::{Properties, TextProp, TextType};
use obs_wrapper::source::*;
use obs_wrapper::wrapper::PtrWrapper;
use openmediatransport::{Codec, FrameType, MediaFrame};

use crate::clock::obs_ns_to_omt_ticks;
use crate::ids::{DEFAULT_AUDIO_FILTER_NAME, PROP_FILTER_NAME};
use crate::send_session::SendSession;

pub struct OmtSendAudioFilter {
    source: SourceRef,
    name_template: String,
    session: Option<SendSession>,
    sample_rate: u32,
    channels: u32,
}

impl OmtSendAudioFilter {
    fn parent_ptr(&self) -> *mut obs_source_t {
        unsafe { obs_filter_get_parent(self.source.as_ptr()) }
    }

    fn source_name(ptr: *mut obs_source_t) -> Option<String> {
        if ptr.is_null() {
            return None;
        }
        let name = unsafe { obs_source_get_name(ptr) };
        if name.is_null() {
            return None;
        }
        let name = unsafe { CStr::from_ptr(name) }.to_string_lossy();
        let name = name.trim();
        (!name.is_empty()).then(|| name.to_string())
    }

    fn resolved_name(&self) -> String {
        let mut name = self.name_template.clone();
        if name.contains("${source}") {
            if let Some(source) = Self::source_name(self.parent_ptr()) {
                name = name.replace("${source}", &source);
            }
        }
        if name.contains("${filter}") {
            if let Some(filter) =
                Self::source_name(unsafe { self.source.as_ptr() } as *mut obs_source_t)
            {
                name = name.replace("${filter}", &filter);
            }
        }
        let name = name.trim();
        if name.is_empty() || name.contains("${source}") || name.contains("${filter}") {
            DEFAULT_AUDIO_FILTER_NAME
                .replace("${source}", "Audio")
                .replace("${filter}", "OMT Audio")
        } else {
            name.to_string()
        }
    }

    fn ensure_session(&mut self) {
        if self.parent_ptr().is_null() {
            self.session = None;
            return;
        }

        let name = self.resolved_name();
        let frame_types = FrameType::AUDIO | FrameType::METADATA;
        if self
            .session
            .as_ref()
            .is_some_and(|session| session.name() == name && session.frame_types() == frame_types)
        {
            return;
        }

        self.session = None;
        match SendSession::start(name, frame_types) {
            Ok(session) => {
                info!("OMT audio filter sender active as '{}'", session.name());
                self.session = Some(session);
            }
            Err(error) => warn!("OMT audio filter sender failed: {error}"),
        }
    }

    fn read_settings(&mut self, settings: &mut DataObj) {
        if let Some(name) = settings.get::<Cow<str>>(ObsString::from(PROP_FILTER_NAME)) {
            let name = name.trim();
            if !name.is_empty() {
                self.name_template = name.to_string();
            }
        }
    }
}

impl Sourceable for OmtSendAudioFilter {
    fn get_id() -> ObsString {
        crate::ids::audio_filter_id()
    }

    fn get_type() -> SourceType {
        SourceType::Filter
    }

    fn create(create: &mut CreatableSourceContext<Self>, source: SourceRef) -> Self {
        let mut audio_info = unsafe { std::mem::zeroed::<obs_audio_info>() };
        unsafe { obs_get_audio_info(&mut audio_info) };
        let mut this = Self {
            source,
            name_template: DEFAULT_AUDIO_FILTER_NAME.to_string(),
            session: None,
            sample_rate: audio_info.samples_per_sec.max(1),
            channels: speaker_channels(audio_info.speakers),
        };
        this.read_settings(&mut create.settings);
        this
    }
}

impl GetNameSource for OmtSendAudioFilter {
    fn get_name() -> ObsString {
        obs_string!("OMT Audio Output Filter (Rust)")
    }
}

impl GetDefaultsSource for OmtSendAudioFilter {
    fn get_defaults(settings: &mut DataObj) {
        settings.set_default::<obs_wrapper::string::ObsString>(
            ObsString::from(PROP_FILTER_NAME),
            ObsString::from(DEFAULT_AUDIO_FILTER_NAME),
        );
        crate::ids::apply_official_plugin_note_default(settings);
    }
}

impl GetPropertiesSource for OmtSendAudioFilter {
    fn get_properties(&mut self) -> Properties {
        let mut props = Properties::new();
        props.add(
            ObsString::from(PROP_FILTER_NAME),
            obs_string!("OMT Audio Source Name (${source} / ${filter})"),
            TextProp::new(TextType::Default),
        );
        crate::ids::add_official_plugin_note(&mut props);
        props
    }
}

impl UpdateSource for OmtSendAudioFilter {
    fn update(&mut self, settings: &mut DataObj, _context: &mut GlobalContext) {
        self.read_settings(settings);
        self.ensure_session();
    }
}

impl FilterAddSource for OmtSendAudioFilter {
    fn filter_add(&mut self, _source: SourceRef) {
        info!("OMT audio-only filter attached");
        self.ensure_session();
    }
}

impl FilterRemoveSource for OmtSendAudioFilter {
    fn filter_remove(&mut self, _source: SourceRef) {
        info!("OMT audio-only filter removed");
        self.session = None;
    }
}

impl FilterAudioSource for OmtSendAudioFilter {
    fn filter_audio(&mut self, audio: &mut obs_wrapper::media::AudioDataContext) {
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let frames = audio.frames();
        if frames == 0 {
            return;
        }

        let channels = (self.channels as usize).clamp(1, 8);
        let mut data = vec![0u8; channels * frames * 4];
        for channel in 0..channels {
            if let Some(samples) = audio.get_channel_as_mut_slice(channel) {
                if samples.is_empty() {
                    continue;
                }
                let bytes = bytemuck_f32(samples);
                let offset = channel * frames * 4;
                if offset + bytes.len() <= data.len() {
                    data[offset..offset + bytes.len()].copy_from_slice(bytes);
                }
            }
        }
        session.push_audio(MediaFrame {
            frame_type: FrameType::AUDIO,
            timestamp: obs_ns_to_omt_ticks(audio.timestamp()),
            codec: Codec::Fpa1 as i32,
            sample_rate: self.sample_rate as i32,
            channels: channels as i32,
            samples_per_channel: frames as i32,
            data,
            ..MediaFrame::default()
        });
    }
}

fn speaker_channels(layout: speaker_layout) -> u32 {
    if layout == speaker_layout_SPEAKERS_MONO {
        1
    } else if layout == speaker_layout_SPEAKERS_2POINT1 {
        3
    } else if layout == speaker_layout_SPEAKERS_4POINT0 {
        4
    } else if layout == speaker_layout_SPEAKERS_4POINT1 {
        5
    } else if layout == speaker_layout_SPEAKERS_5POINT1 {
        6
    } else if layout == speaker_layout_SPEAKERS_7POINT1 {
        8
    } else {
        2
    }
}

fn bytemuck_f32(samples: &[f32]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(samples.as_ptr() as *const u8, samples.len() * 4) }
}

impl Drop for OmtSendAudioFilter {
    fn drop(&mut self) {
        info!("OMT audio-only filter destroyed");
        self.session = None;
    }
}

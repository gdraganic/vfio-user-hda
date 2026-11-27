// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Goran Draganić

//! HD Audio codecs modelled on QEMU's hda-output, hda-duplex and hda-micro
//! (hw/audio/hda-codec-common.h), with or without mixer emulation. Windows'
//! inbox HdAudio.sys drives them as generic HDAUDIO\FUNC_01 functions.
//!
//!   NID 0  root
//!   NID 1  audio function group
//!   NID 2  DAC (stereo output converter)
//!   NID 3  output pin <- NID 2: line out (output, duplex) or speaker (micro)
//!   NID 4  ADC (stereo input converter) <- NID 5      [duplex, micro]
//!   NID 5  input pin: line in (duplex) or microphone (micro)  [duplex, micro]
//!
//! No pin has presence detection, so Windows treats every jack as plugged.

use std::str::FromStr;

// Parameters (verb F00).
const PAR_VENDOR_ID: u8 = 0x00;
const PAR_SUBSYSTEM_ID: u8 = 0x01;
const PAR_REV_ID: u8 = 0x02;
const PAR_NODE_COUNT: u8 = 0x04;
const PAR_FUNCTION_TYPE: u8 = 0x05;
const PAR_AUDIO_FG_CAP: u8 = 0x08;
const PAR_AUDIO_WIDGET_CAP: u8 = 0x09;
const PAR_PCM: u8 = 0x0a;
const PAR_STREAM: u8 = 0x0b;
const PAR_PIN_CAP: u8 = 0x0c;
const PAR_AMP_IN_CAP: u8 = 0x0d;
const PAR_CONNLIST_LEN: u8 = 0x0e;
const PAR_AMP_OUT_CAP: u8 = 0x12;

const WCAP_STEREO: u32 = 1 << 0;
const WCAP_IN_AMP: u32 = 1 << 1;
const WCAP_OUT_AMP: u32 = 1 << 2;
const WCAP_AMP_OVRD: u32 = 1 << 3;
const WCAP_FORMAT_OVRD: u32 = 1 << 4;
const WCAP_CONN_LIST: u32 = 1 << 8;
const WID_AUD_OUT: u32 = 0x0;
const WID_AUD_IN: u32 = 0x1;
const WID_PIN: u32 = 0x4;
const WCAP_TYPE_SHIFT: u32 = 20;

/// 16-bit samples at 16..96 kHz, as QEMU.
const PCM_FORMATS: u32 = (1 << 17) | 0x1fc;
const SUPFMT_PCM: u32 = 1 << 0;
const PINCAP_OUT: u32 = 1 << 4;
const PINCAP_IN: u32 = 1 << 5;
const PINCTL_IN_EN: u8 = 1 << 5;
const PINCTL_OUT_EN: u8 = 1 << 6;

/// Amp steps; step size field 3 = 1 dB per step, offset 0x4a = 0 dB at the top.
pub const AMP_STEPS: u8 = 0x4a;
const AMP_CAPS: u32 = (1 << 31) | AMP_STEPS as u32 | ((AMP_STEPS as u32) << 8) | (3 << 16);

// Pin default configuration: port complex (jack), device, color, association.
const JACK_LINE_OUT: u32 = 0x0;
const JACK_SPEAKER: u32 = 0x1;
const JACK_LINE_IN: u32 = 0x8;
const JACK_MIC_IN: u32 = 0xa;
const COLOR_GREEN: u32 = 0x4;
const COLOR_RED: u32 = 0x5;
const fn pin_config(device: u32, color: u32, assoc: u32) -> u32 {
    (device << 20) | (color << 12) | assoc
}

pub const NID_DAC: u8 = 2;
pub const NID_OUT: u8 = 3;
pub const NID_ADC: u8 = 4;
pub const NID_IN: u8 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// DAC + line out.
    Output,
    /// DAC + line out, ADC + line in.
    Duplex,
    /// DAC + speaker, ADC + microphone.
    Micro,
}

impl FromStr for Kind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "output" => Ok(Kind::Output),
            "duplex" => Ok(Kind::Duplex),
            "micro" => Ok(Kind::Micro),
            _ => Err(format!("unknown codec {s:?} (output, duplex, micro)")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Amp {
    pub gain: u8,
    pub mute: bool,
}

impl Amp {
    /// Linear factor for this amp: `gain - offset` dB (1 dB steps, 0 dB at the
    /// top of the range); 0 when muted.
    pub fn factor(&self) -> f32 {
        if self.mute {
            0.0
        } else {
            10f32.powf((f32::from(self.gain) - f32::from(AMP_STEPS)) / 20.0)
        }
    }
}

/// One converter (DAC or ADC): the stream it is bound to, its format and amp.
#[derive(Debug, Clone, Copy)]
pub struct Converter {
    /// Stream tag (1..15) the converter takes data from / gives data to; 0 = idle.
    pub stream_tag: u8,
    pub channel: u8,
    pub format: u16,
    pub left: Amp,
    pub right: Amp,
}

impl Default for Converter {
    fn default() -> Self {
        let unity = Amp {
            gain: AMP_STEPS,
            mute: false,
        };
        Converter {
            stream_tag: 0,
            channel: 0,
            format: 0,
            left: unity,
            right: unity,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Codec {
    pub kind: Kind,
    /// Mixer emulation: advertise amps and apply their gain and mute to the
    /// audio (QEMU's `mixer=on`, its default).
    pub mixer: bool,
    pub dac: Converter,
    pub adc: Option<Converter>,
    out_pinctl: u8,
    in_pinctl: u8,
    power: [u8; 6],
}

impl Codec {
    pub fn new(kind: Kind, mixer: bool) -> Self {
        Codec {
            kind,
            mixer,
            dac: Converter::default(),
            adc: (kind != Kind::Output).then(Converter::default),
            out_pinctl: PINCTL_OUT_EN,
            in_pinctl: PINCTL_IN_EN,
            power: [0; 6],
        }
    }

    pub fn vendor_id(&self) -> u32 {
        let id = match self.kind {
            Kind::Output => 0x11,
            Kind::Duplex => 0x21,
            Kind::Micro => 0x31,
        };
        0x1af4_0000 | (id + u32::from(self.mixer))
    }

    fn last_nid(&self) -> u8 {
        if self.adc.is_some() {
            NID_IN
        } else {
            NID_OUT
        }
    }

    fn amp_caps(&self) -> u32 {
        if self.mixer {
            AMP_CAPS
        } else {
            0
        }
    }

    /// Gain factors (left, right) of a converter as the mixer applies them.
    pub fn factors(&self, c: &Converter) -> (f32, f32) {
        if self.mixer {
            (c.left.factor(), c.right.factor())
        } else {
            (1.0, 1.0)
        }
    }

    fn param(&self, nid: u8, id: u8) -> u32 {
        let has_adc = self.adc.is_some();
        match (nid, id) {
            (0, PAR_VENDOR_ID) | (0, PAR_SUBSYSTEM_ID) | (1, PAR_SUBSYSTEM_ID) => self.vendor_id(),
            (0, PAR_REV_ID) => 0x0010_0101,
            (0, PAR_NODE_COUNT) => 0x0001_0001,
            (1, PAR_FUNCTION_TYPE) => 0x01, // audio function group
            (1, PAR_NODE_COUNT) => 0x0002_0000 | if has_adc { 4 } else { 2 },
            (1, PAR_AUDIO_FG_CAP) => 0x0000_0808,
            (1, PAR_PCM) | (NID_DAC, PAR_PCM) | (NID_ADC, PAR_PCM) => PCM_FORMATS,
            (1, PAR_STREAM) | (NID_DAC, PAR_STREAM) | (NID_ADC, PAR_STREAM) => SUPFMT_PCM,
            (NID_DAC, PAR_AUDIO_WIDGET_CAP) => {
                (WID_AUD_OUT << WCAP_TYPE_SHIFT)
                    | WCAP_FORMAT_OVRD
                    | WCAP_AMP_OVRD
                    | WCAP_OUT_AMP
                    | WCAP_STEREO
            }
            (NID_DAC, PAR_AMP_OUT_CAP) => self.amp_caps(),
            (NID_OUT, PAR_AUDIO_WIDGET_CAP) => {
                (WID_PIN << WCAP_TYPE_SHIFT) | WCAP_CONN_LIST | WCAP_STEREO
            }
            (NID_OUT, PAR_PIN_CAP) => PINCAP_OUT,
            (NID_OUT, PAR_CONNLIST_LEN) | (NID_ADC, PAR_CONNLIST_LEN) => 1,
            (NID_ADC, PAR_AUDIO_WIDGET_CAP) => {
                (WID_AUD_IN << WCAP_TYPE_SHIFT)
                    | WCAP_CONN_LIST
                    | WCAP_FORMAT_OVRD
                    | WCAP_AMP_OVRD
                    | WCAP_IN_AMP
                    | WCAP_STEREO
            }
            (NID_ADC, PAR_AMP_IN_CAP) => self.amp_caps(),
            (NID_IN, PAR_AUDIO_WIDGET_CAP) => (WID_PIN << WCAP_TYPE_SHIFT) | WCAP_STEREO,
            (NID_IN, PAR_PIN_CAP) => PINCAP_IN,
            _ => 0,
        }
    }

    fn pin_config(&self, nid: u8) -> u32 {
        match (nid, self.kind) {
            (NID_OUT, Kind::Micro) => pin_config(JACK_SPEAKER, COLOR_GREEN, 0x10),
            (NID_OUT, _) => pin_config(JACK_LINE_OUT, COLOR_GREEN, 0x10),
            (NID_IN, Kind::Micro) => pin_config(JACK_MIC_IN, COLOR_RED, 0x20),
            (NID_IN, _) => pin_config(JACK_LINE_IN, COLOR_RED, 0x20),
            _ => 0,
        }
    }

    fn converter(&mut self, nid: u8) -> Option<&mut Converter> {
        match nid {
            NID_DAC => Some(&mut self.dac),
            NID_ADC => self.adc.as_mut(),
            _ => None,
        }
    }

    /// Executes one verb (the low 20 bits of a CORB entry) on `nid` and returns
    /// the solicited response. Unknown nodes and verbs answer 0, as QEMU does.
    pub fn command(&mut self, nid: u8, data: u32) -> u32 {
        if nid > self.last_nid() {
            return 0;
        }
        // 12-bit verbs carry an 8-bit payload; 4-bit verbs (2xx/3xx/Axx/Bxx) a
        // 16-bit one. Verbs whose bits 18:16 are 111 (7xx, Fxx) are 12-bit.
        let (verb, payload) = if data & 0x70000 == 0x70000 {
            ((data >> 8) & 0xfff, data & 0xff)
        } else {
            ((data >> 8) & 0xf00, data & 0xffff)
        };
        let resp = match (verb, nid) {
            (0xf00, _) => self.param(nid, payload as u8),
            (0xf20, _) => self.vendor_id(),
            (0xf02, NID_OUT) if payload == 0 => u32::from(NID_DAC),
            (0xf02, NID_ADC) if payload == 0 && self.adc.is_some() => u32::from(NID_IN),
            (0xf1c, NID_OUT) | (0xf1c, NID_IN) => self.pin_config(nid),
            (0xf07, NID_OUT) => u32::from(self.out_pinctl),
            (0xf07, NID_IN) => u32::from(self.in_pinctl),
            (0x707, NID_OUT) => {
                self.out_pinctl = payload as u8;
                0
            }
            (0x707, NID_IN) => {
                self.in_pinctl = payload as u8;
                0
            }
            (0x706, _) => {
                if let Some(c) = self.converter(nid) {
                    c.stream_tag = ((payload >> 4) & 0xf) as u8;
                    c.channel = (payload & 0xf) as u8;
                }
                0
            }
            (0xf06, _) => self
                .converter(nid)
                .map_or(0, |c| u32::from(c.stream_tag) << 4 | u32::from(c.channel)),
            (0x200, _) => {
                if let Some(c) = self.converter(nid) {
                    c.format = payload as u16;
                }
                0
            }
            (0xa00, _) => self.converter(nid).map_or(0, |c| u32::from(c.format)),
            (0xb00, _) => self.converter(nid).map_or(0, |c| {
                // bit13: left (1) / right (0)
                let amp = if payload & (1 << 13) != 0 {
                    c.left
                } else {
                    c.right
                };
                u32::from(amp.gain) | if amp.mute { 0x80 } else { 0 }
            }),
            (0x300, _) => {
                if let Some(c) = self.converter(nid) {
                    let amp = Amp {
                        gain: ((payload & 0x7f) as u8).min(AMP_STEPS),
                        mute: payload & 0x80 != 0,
                    };
                    if payload & (1 << 13) != 0 {
                        c.left = amp;
                    }
                    if payload & (1 << 12) != 0 {
                        c.right = amp;
                    }
                }
                0
            }
            (0x705, _) => {
                self.power[nid as usize] = (payload & 0xf) as u8;
                0
            }
            (0xf05, _) => {
                let ps = u32::from(self.power[nid as usize]);
                (ps << 4) | ps // actual state | setting
            }
            (0xf09, NID_OUT) | (0xf09, NID_IN) => 1 << 31, // presence: plugged
            (0x7ff, 1) => {
                *self = Codec::new(self.kind, self.mixer); // function group reset
                0
            }
            _ => 0,
        };
        log::debug!("codec nid={nid} verb={verb:#05x} payload={payload:#x} -> {resp:#010x}");
        resp
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Encodes a verb the way the controller hands it to the codec.
    fn q(c: &mut Codec, nid: u8, verb: u32, payload: u32) -> u32 {
        let data = if verb & 0x700 == 0x700 {
            (verb << 8) | (payload & 0xff)
        } else {
            ((verb & 0xf00) << 8) | (payload & 0xffff)
        };
        c.command(nid, data)
    }

    #[test]
    fn output_codec_has_dac_and_line_out_only() {
        let mut c = Codec::new(Kind::Output, true);
        assert_eq!(q(&mut c, 0, 0xf00, 0x00), 0x1af4_0012);
        assert_eq!(q(&mut c, 1, 0xf00, 0x04), 0x0002_0002);
        assert_eq!(q(&mut c, 2, 0xf00, 0x09) >> 20, 0, "DAC");
        assert_eq!(q(&mut c, 3, 0xf00, 0x09) >> 20, 4, "pin");
        assert_eq!(q(&mut c, 3, 0xf02, 0), 2);
        assert_eq!(q(&mut c, 3, 0xf1c, 0), 0x0000_4010, "green line out");
        assert_eq!(q(&mut c, 4, 0xf00, 0x09), 0, "no ADC");
    }

    #[test]
    fn duplex_and_micro_add_an_adc_and_input_pin() {
        for (kind, id, out_cfg, in_cfg) in [
            (Kind::Duplex, 0x1af4_0022, 0x0000_4010, 0x0080_5020),
            (Kind::Micro, 0x1af4_0032, 0x0010_4010, 0x00a0_5020),
        ] {
            let mut c = Codec::new(kind, true);
            assert_eq!(q(&mut c, 0, 0xf00, 0x00), id);
            assert_eq!(q(&mut c, 1, 0xf00, 0x04), 0x0002_0004);
            let adc = q(&mut c, 4, 0xf00, 0x09);
            assert_eq!(adc >> 20, 1, "audio input");
            assert_ne!(adc & WCAP_IN_AMP, 0);
            assert_eq!(q(&mut c, 4, 0xf00, 0x0e), 1);
            assert_eq!(q(&mut c, 4, 0xf02, 0), 5, "ADC <- input pin");
            assert_eq!(q(&mut c, 5, 0xf00, 0x0c), PINCAP_IN);
            assert_eq!(q(&mut c, 4, 0xf00, 0x0d), AMP_CAPS);
            assert_eq!(q(&mut c, 3, 0xf1c, 0), out_cfg);
            assert_eq!(q(&mut c, 5, 0xf1c, 0), in_cfg);
            assert_eq!(q(&mut c, 5, 0xf07, 0), u32::from(PINCTL_IN_EN));
        }
    }

    #[test]
    fn mixer_off_hides_amps_and_ignores_gain() {
        let mut c = Codec::new(Kind::Duplex, false);
        assert_eq!(q(&mut c, 0, 0xf00, 0x00), 0x1af4_0021);
        assert_eq!(q(&mut c, 2, 0xf00, 0x12), 0);
        assert_eq!(q(&mut c, 4, 0xf00, 0x0d), 0);
        q(&mut c, 2, 0x300, 0xb080); // mute both
        assert_eq!(c.factors(&c.dac), (1.0, 1.0));
    }

    #[test]
    fn converters_bind_streams_formats_and_amps_independently() {
        let mut c = Codec::new(Kind::Micro, true);
        q(&mut c, 2, 0x706, 0x10);
        q(&mut c, 4, 0x706, 0x21);
        q(&mut c, 2, 0x200, 0x0011);
        q(&mut c, 4, 0x200, 0x4010);
        assert_eq!(
            (
                c.dac.stream_tag,
                c.adc.unwrap().stream_tag,
                c.adc.unwrap().channel
            ),
            (1, 2, 1)
        );
        assert_eq!(q(&mut c, 4, 0xa00, 0), 0x4010);
        assert_eq!(q(&mut c, 2, 0xf06, 0), 0x10);
        // ADC input amp: left only, gain 0x40, unmuted
        q(&mut c, 4, 0x300, 0x6040);
        assert_eq!(q(&mut c, 4, 0xb00, 0x2000), 0x40);
        assert_eq!(
            q(&mut c, 4, 0xb00, 0x0000),
            u32::from(AMP_STEPS),
            "right untouched"
        );
        // DAC: mute right
        q(&mut c, 2, 0x300, 0x90ca);
        let (l, r) = c.factors(&c.dac);
        assert_eq!((l, r), (1.0, 0.0));
        let (l, _) = c.factors(&c.adc.unwrap());
        assert!((l - 10f32.powf(-10.0 / 20.0)).abs() < 1e-6, "0x40 = -10 dB");
    }

    #[test]
    fn function_reset_restores_defaults() {
        let mut c = Codec::new(Kind::Duplex, true);
        q(&mut c, 4, 0x706, 0x30);
        q(&mut c, 1, 0x7ff, 0);
        assert_eq!(c.adc.unwrap().stream_tag, 0);
    }
}

//! What we need to know about an H.264 byte stream (ADR-0043).
//!
//! The hardware encoder hands over Annex B access units and the SDK forwards
//! them untouched, so two things nobody else does are ours: telling a keyframe
//! from a delta, and making sure every keyframe carries its SPS and PPS. Some
//! drivers emit them only once, at the very start — whoever joins later would
//! then receive a keyframe that cannot be decoded.

const NAL_SLICE: u8 = 1;
const NAL_IDR: u8 = 5;
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;

/// One access unit, ready to publish.
#[derive(Debug, PartialEq, Eq)]
pub struct AccessUnit {
    pub payload: Vec<u8>,
    pub keyframe: bool,
}

/// Offsets of each NAL unit, start code included, with its type.
fn nal_units(data: &[u8]) -> Vec<(usize, u8)> {
    let mut found = Vec::new();
    let mut at = 0;
    while at + 3 < data.len() {
        if data[at] == 0 && data[at + 1] == 0 && data[at + 2] == 1 {
            // O codigo de 4 bytes e o de 3 com um zero antes: o zero pertence a
            // esta unidade, e nao ao fim da anterior.
            let start = if at > 0 && data[at - 1] == 0 {
                at - 1
            } else {
                at
            };
            found.push((start, data[at + 3] & 0x1f));
            at += 3;
        } else {
            at += 1;
        }
    }
    found
}

/// Remembers the parameter sets and puts them back where they are missing.
#[derive(Default)]
pub struct ParameterSets {
    cached: Vec<u8>,
}

impl ParameterSets {
    /// `None` when there is no picture in `payload` — a buffer holding only
    /// parameter sets, or something that is not Annex B at all.
    pub fn complete(&mut self, payload: Vec<u8>) -> Option<AccessUnit> {
        let units = nal_units(&payload);
        let mut parameters = Vec::new();
        for (index, (start, kind)) in units.iter().enumerate() {
            if matches!(*kind, NAL_SPS | NAL_PPS) {
                let end = units.get(index + 1).map_or(payload.len(), |next| next.0);
                parameters.extend_from_slice(&payload[*start..end]);
            }
        }
        let carries_sps = units.iter().any(|(_, kind)| *kind == NAL_SPS);
        if carries_sps {
            self.cached = parameters;
        }

        let keyframe = units.iter().any(|(_, kind)| *kind == NAL_IDR);
        if !keyframe && !units.iter().any(|(_, kind)| *kind == NAL_SLICE) {
            return None;
        }
        if keyframe && !carries_sps {
            let mut whole = self.cached.clone();
            whole.extend_from_slice(&payload);
            return Some(AccessUnit {
                payload: whole,
                keyframe,
            });
        }
        Some(AccessUnit { payload, keyframe })
    }

    /// Whether a keyframe can be made decodable yet.
    pub fn known(&self) -> bool {
        !self.cached.is_empty()
    }
}

/// The floor keeps a collapsing estimate from asking the driver for a bitrate
/// it refuses; below this the picture is already unusable.
const MIN_BITRATE: u32 = 200_000;

/// The encoder's target for what the congestion controller asked.
///
/// Dez por cento abaixo de proposito. O libwebrtc descarta quadro **antes** do
/// repasse quando o encoder estoura o alvo, e um delta descartado depois de
/// codificado quebra a cadeia de referencia: quem assiste ve a imagem se
/// desmanchar ate o proximo quadro-chave. `None` quando a trilha esta pausada.
pub fn target_bitrate(requested_bps: u64, max_bps: u64) -> Option<u32> {
    if requested_bps == 0 {
        return None;
    }
    let target = requested_bps.min(max_bps) / 10 * 9;
    Some(u32::try_from(target).unwrap_or(u32::MAX).max(MIN_BITRATE))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS: &[u8] = &[0, 0, 0, 1, 0x67, 0x64, 0, 0x2a];
    const PPS: &[u8] = &[0, 0, 0, 1, 0x68, 0xee, 0x3c];
    const IDR: &[u8] = &[0, 0, 1, 0x65, 0x88, 0x84];
    const DELTA: &[u8] = &[0, 0, 0, 1, 0x41, 0x9a, 0x02];

    #[test]
    fn a_keyframe_that_already_carries_its_parameter_sets_is_untouched() {
        let mut sets = ParameterSets::default();
        let unit = [SPS, PPS, IDR].concat();
        assert_eq!(
            sets.complete(unit.clone()),
            Some(AccessUnit {
                payload: unit,
                keyframe: true
            })
        );
        assert!(sets.known());
    }

    #[test]
    fn a_bare_keyframe_gets_the_parameter_sets_it_is_missing() {
        // Quem entra no meio da transmissao recebe este quadro primeiro.
        let mut sets = ParameterSets::default();
        let _ = sets.complete([SPS, PPS, IDR].concat());
        let unit = sets.complete(IDR.to_vec()).expect("tem imagem");
        assert!(unit.keyframe);
        assert_eq!(unit.payload, [SPS, PPS, IDR].concat());
    }

    #[test]
    fn a_delta_frame_is_never_a_keyframe_and_gains_nothing() {
        let mut sets = ParameterSets::default();
        let _ = sets.complete([SPS, PPS, IDR].concat());
        assert_eq!(
            sets.complete(DELTA.to_vec()),
            Some(AccessUnit {
                payload: DELTA.to_vec(),
                keyframe: false
            })
        );
    }

    #[test]
    fn parameter_sets_alone_are_kept_but_not_published() {
        let mut sets = ParameterSets::default();
        assert_eq!(sets.complete([SPS, PPS].concat()), None);
        assert!(sets.known());
        let unit = sets.complete(IDR.to_vec()).expect("tem imagem");
        assert_eq!(unit.payload, [SPS, PPS, IDR].concat());
    }

    #[test]
    fn garbage_is_not_a_picture() {
        let mut sets = ParameterSets::default();
        assert_eq!(sets.complete(vec![]), None);
        assert_eq!(sets.complete(vec![0, 0, 1]), None);
        assert_eq!(sets.complete(vec![9; 40]), None);
    }

    #[test]
    fn the_encoder_stays_under_what_the_network_asked_for() {
        assert_eq!(target_bitrate(4_000_000, 6_000_000), Some(3_600_000));
        assert_eq!(target_bitrate(50_000_000, 6_000_000), Some(5_400_000));
        assert_eq!(target_bitrate(100_000, 6_000_000), Some(MIN_BITRATE));
        assert_eq!(target_bitrate(0, 6_000_000), None);
    }
}

//! The H.264 encoder on the graphics card, through Media Foundation (ADR-0043).
//!
//! NVIDIA, AMD and Intel each register theirs as an asynchronous transform, so
//! one implementation covers the three. Asynchronous means it says when it wants
//! input and when it has output; the caller polls both.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};

use windows::core::{Interface, GUID, PWSTR};
use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_CBR, eAVEncH264VProfile_Base, eAVEncH264VProfile_High,
    eAVEncH264VProfile_Main, CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMF2DBuffer,
    IMFActivate, IMFAttributes, IMFDXGIDeviceManager, IMFMediaEventGenerator, IMFMediaType,
    IMFSample, IMFTransform, MEError, METransformHaveOutput, METransformNeedInput,
    MFCreateAttributes, MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFNominalRange_16_235, MFTEnum2,
    MFT_FRIENDLY_NAME_Attribute, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFVideoPrimaries_BT709, MFVideoTransFunc_709,
    MFVideoTransferMatrix_BT709, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_ADAPTER_LUID,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MF_EVENT_FLAG_NO_WAIT, MF_E_NO_EVENTS_AVAILABLE,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_NOMINAL_RANGE,
    MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;

use super::h264::{AccessUnit, ParameterSets};
use super::GpuError;
use crate::capture::Size;

/// Media Foundation counts time in 100 ns units.
const TICKS_PER_SECOND: i64 = 10_000_000;
/// How far a frame's time may come back from the one it went in with.
///
/// Um driver que guarda o tempo em microssegundos, ou no relogio de 90 kHz do
/// H.264, devolve um numero um pouco diferente. Bem menos que um quadro.
pub const ROUNDING: i64 = TICKS_PER_SECOND / 1000;
/// How long an encoder may sit on a frame, or refuse new ones, before we call it
/// dead. Longe de qualquer engasgo normal, inclusive com a GPU em 100%.
const STALLED: Duration = Duration::from_secs(4);
/// Seconds between keyframes nobody asked for.
///
/// Quem entra pede o seu, entao isto e so a rede de seguranca: se um quadro se
/// perder num ponto que ninguem percebe, a imagem se conserta em no maximo isto.
const KEYFRAME_EVERY_S: u32 = 4;

pub fn since(start: Instant) -> i64 {
    i64::try_from(start.elapsed().as_nanos() / 100).unwrap_or(i64::MAX)
}

/// One encoded picture and the time its frame was captured.
pub struct Encoded {
    pub unit: AccessUnit,
    pub time: i64,
}

pub struct Encoder {
    activate: IMFActivate,
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    codec: ICodecAPI,
    /// Precisa viver tanto quanto o transform.
    _manager: IMFDXGIDeviceManager,
    input: u32,
    output: u32,
    pub name: String,
    pub size: Size,
    fps: u32,
    bitrate: u32,
    /// Frames the encoder said it wants and has not been given.
    wanted: u32,
    /// Capture times of the frames inside the encoder, oldest first.
    inside: VecDeque<(i64, Instant)>,
    /// Since when it has not asked for a frame.
    starved: Option<Instant>,
    sets: ParameterSets,
}

/// The hardware encoders registered for one graphics card, best first.
pub fn available(adapter: LUID) -> Result<Vec<IMFActivate>, GpuError> {
    let step = |error: windows::core::Error| GpuError::at("procurando encoders", &error);
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    unsafe {
        let mut filter: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut filter, 1).map_err(step)?;
        let filter = filter.ok_or(GpuError::Missing("o filtro de encoders"))?;
        let mut luid = [0u8; 8];
        luid[..4].copy_from_slice(&adapter.LowPart.to_ne_bytes());
        luid[4..].copy_from_slice(&adapter.HighPart.to_ne_bytes());
        // Sem o filtro, uma maquina com duas placas devolveria o encoder da outra,
        // que recusa as texturas desta.
        filter
            .SetBlob(&MFT_ENUM_ADAPTER_LUID, &luid)
            .map_err(step)?;

        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &filter,
            &mut list,
            &mut count,
        )
        .map_err(step)?;
        if list.is_null() {
            return Ok(Vec::new());
        }
        let found = (0..count as usize)
            .filter_map(|index| std::ptr::read(list.add(index)))
            .collect();
        CoTaskMemFree(Some(list as *const _));
        Ok(found)
    }
}

fn friendly_name(activate: &IMFActivate) -> String {
    let mut text = PWSTR::null();
    let mut length = 0u32;
    unsafe {
        if activate
            .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut text, &mut length)
            .is_err()
            || text.is_null()
        {
            return "encoder da placa de video".to_owned();
        }
        let name = text.to_string().unwrap_or_default();
        CoTaskMemFree(Some(text.0 as *const _));
        name
    }
}

fn pair(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}

fn media_type(subtype: &GUID, size: Size, fps: u32) -> windows::core::Result<IMFMediaType> {
    unsafe {
        let kind = MFCreateMediaType()?;
        kind.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        kind.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        kind.SetUINT64(&MF_MT_FRAME_SIZE, pair(size.width, size.height))?;
        kind.SetUINT64(&MF_MT_FRAME_RATE, pair(fps, 1))?;
        kind.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
        kind.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        // A cor viaja escrita no video: sem isto cada decodificador adivinha a
        // matriz, e adivinhar errado desloca todos os tons.
        kind.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        kind.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        kind.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        kind.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(kind)
    }
}

impl Encoder {
    pub fn open(
        activate: IMFActivate,
        device: &ID3D11Device,
        size: Size,
        fps: u32,
        bitrate: u32,
    ) -> Result<Self, GpuError> {
        let name = friendly_name(&activate);
        let step = |what: &'static str| {
            let name = name.clone();
            move |error: windows::core::Error| GpuError::Failed(format!("{name}: {what}: {error}"))
        };
        unsafe {
            let transform: IMFTransform = activate.ActivateObject().map_err(step("nao ativou"))?;
            let attributes = transform.GetAttributes().map_err(step("sem atributos"))?;
            if attributes.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) == 0 {
                return Err(GpuError::Missing("um encoder assincrono"));
            }
            attributes
                .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                .map_err(step("nao destravou"))?;
            let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);

            let mut token = 0u32;
            let mut manager: Option<IMFDXGIDeviceManager> = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)
                .map_err(step("sem gerenciador de GPU"))?;
            let manager = manager.ok_or(GpuError::Missing("o gerenciador de GPU"))?;
            manager
                .ResetDevice(device, token)
                .map_err(step("recusou a GPU"))?;
            transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                .map_err(step("recusou a GPU"))?;

            // Numeracao fixa a partir de zero quando nao implementam a consulta,
            // que e o caso comum.
            let (mut input, mut output) = ([0u32], [0u32]);
            if transform.GetStreamIDs(&mut input, &mut output).is_err() {
                (input, output) = ([0], [0]);
            }
            let (input, output) = (input[0], output[0]);

            let codec: ICodecAPI = transform.cast().map_err(step("sem controles"))?;
            // Cada driver implementa um subconjunto. O que recusar fica no padrao
            // dele; o que nao da para dispensar e conferido no aquecimento.
            let set = |property: &GUID, value: VARIANT| {
                let _ = codec.SetValue(property, &value);
            };
            set(
                &CODECAPI_AVEncCommonRateControlMode,
                VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
            );
            set(&CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(bitrate));
            set(&CODECAPI_AVEncCommonMaxBitRate, VARIANT::from(bitrate));
            // Meio segundo de folga: menos espreme demais o quadro-chave, mais
            // vira rajada que a rede paga em atraso.
            set(&CODECAPI_AVEncCommonBufferSize, VARIANT::from(bitrate / 2));
            set(&CODECAPI_AVLowLatencyMode, VARIANT::from(true));
            // Quadro B chega fora de ordem, e o WebRTC nao reordena.
            set(&CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32));
            set(
                &CODECAPI_AVEncMPVGOPSize,
                VARIANT::from(fps * KEYFRAME_EVERY_S),
            );

            // High primeiro: e o que melhor segura texto no mesmo bitrate.
            let mut accepted = Err(GpuError::Missing("um perfil H.264 aceito"));
            for profile in [
                eAVEncH264VProfile_High,
                eAVEncH264VProfile_Main,
                eAVEncH264VProfile_Base,
            ] {
                let kind = media_type(&MFVideoFormat_H264, size, fps)
                    .map_err(step("descrevendo a saida"))?;
                kind.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)
                    .map_err(step("descrevendo a saida"))?;
                kind.SetUINT32(&MF_MT_MPEG2_PROFILE, profile.0 as u32)
                    .map_err(step("descrevendo a saida"))?;
                accepted = transform
                    .SetOutputType(output, &kind, 0)
                    .map_err(step("recusou o formato de saida"));
                if accepted.is_ok() {
                    break;
                }
            }
            accepted?;
            let kind = media_type(&MFVideoFormat_NV12, size, fps)
                .map_err(step("descrevendo a entrada"))?;
            transform
                .SetInputType(input, &kind, 0)
                .map_err(step("recusou o formato de entrada"))?;

            let events: IMFMediaEventGenerator = transform.cast().map_err(step("sem eventos"))?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(step("nao comecou"))?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(step("nao comecou"))?;

            Ok(Self {
                activate,
                transform,
                events,
                codec,
                _manager: manager,
                input,
                output,
                name,
                size,
                fps,
                bitrate,
                wanted: 0,
                inside: VecDeque::new(),
                starved: None,
                sets: ParameterSets::default(),
            })
        }
    }

    fn failed(&self, what: &str, error: &windows::core::Error) -> GpuError {
        GpuError::Failed(format!("{}: {what}: {error}", self.name))
    }

    /// Whether a frame offered now would be taken.
    pub fn ready(&self) -> bool {
        self.wanted > 0
    }

    /// Whether there is output still to come.
    pub fn busy(&self) -> bool {
        !self.inside.is_empty()
    }

    pub fn knows_parameter_sets(&self) -> bool {
        self.sets.known()
    }

    /// Restarts the stall clocks after a pause of ours.
    ///
    /// Alguns encoders seguram o ultimo quadro ate chegar o seguinte. Sem isto,
    /// voltar de uma pausa longa pareceria um encoder travado.
    pub fn resume(&mut self) {
        self.starved = None;
        for (_, at) in &mut self.inside {
            *at = Instant::now();
        }
    }

    /// Follows the congestion controller. Ignores changes too small to see.
    pub fn set_bitrate(&mut self, bitrate: u32) {
        if bitrate.abs_diff(self.bitrate) < self.bitrate / 20 {
            return;
        }
        let accepted = unsafe {
            let _ = self
                .codec
                .SetValue(&CODECAPI_AVEncCommonMaxBitRate, &VARIANT::from(bitrate));
            self.codec
                .SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bitrate))
        };
        match accepted {
            Ok(()) => self.bitrate = bitrate,
            Err(error) => eprintln!("gpu: {} recusou o bitrate {bitrate}: {error}", self.name),
        }
    }

    pub fn bitrate(&self) -> u32 {
        self.bitrate
    }

    /// Hands over one NV12 texture. Call only when `ready`.
    pub fn submit(
        &mut self,
        texture: &ID3D11Texture2D,
        time: i64,
        keyframe: bool,
    ) -> Result<(), GpuError> {
        let done = unsafe {
            if keyframe {
                let _ = self
                    .codec
                    .SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32));
            }
            (|| {
                let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)?;
                // O buffer nasce com comprimento zero, e um encoder que confere
                // isso trata o quadro como vazio.
                let length = buffer.cast::<IMF2DBuffer>()?.GetContiguousLength()?;
                buffer.SetCurrentLength(length)?;
                let sample = MFCreateSample()?;
                sample.AddBuffer(&buffer)?;
                sample.SetSampleTime(time)?;
                sample.SetSampleDuration(TICKS_PER_SECOND / i64::from(self.fps.max(1)))?;
                self.transform.ProcessInput(self.input, &sample, 0)
            })()
        };
        done.map_err(|error| self.failed("recusou um quadro", &error))?;
        self.wanted = self.wanted.saturating_sub(1);
        self.inside.push_back((time, Instant::now()));
        Ok(())
    }

    /// Collects whatever finished since the last call.
    pub fn poll(&mut self, ready: &mut Vec<Encoded>) -> Result<(), GpuError> {
        loop {
            let event = match unsafe { self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => event,
                Err(error) if error.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(error) => return Err(self.failed("parou de responder", &error)),
            };
            let kind = unsafe { event.GetType() }
                .map_err(|error| self.failed("evento ilegivel", &error))?
                as i32;
            if kind == METransformNeedInput.0 {
                self.wanted += 1;
            } else if kind == METransformHaveOutput.0 {
                if let Some(encoded) = self.take()? {
                    ready.push(encoded);
                }
            } else if kind == MEError.0 {
                let status = unsafe { event.GetStatus() }.unwrap_or_default();
                return Err(self.failed("falhou", &status.into()));
            }
        }

        if self.wanted > 0 {
            self.starved = None;
        } else {
            self.starved.get_or_insert_with(Instant::now);
        }
        let held = self.inside.front().map(|(_, at)| at.elapsed());
        let refusing = self.starved.map(|at| at.elapsed());
        if held.max(refusing).is_some_and(|age| age > STALLED) {
            return Err(GpuError::Failed(format!("{} travou", self.name)));
        }
        Ok(())
    }

    fn take(&mut self) -> Result<Option<Encoded>, GpuError> {
        let info = unsafe { self.transform.GetOutputStreamInfo(self.output) }
            .map_err(|error| self.failed("sem saida", &error))?;
        let provides =
            (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
        let sample = if info.dwFlags & provides == 0 {
            // Raro em hardware, mas permitido: o encoder quer que a memoria seja
            // nossa.
            let made = unsafe {
                MFCreateSample().and_then(|sample| {
                    let buffer = MFCreateMemoryBuffer(info.cbSize.max(1 << 20))?;
                    sample.AddBuffer(&buffer)?;
                    Ok(sample)
                })
            };
            Some(made.map_err(|error| self.failed("sem memoria de saida", &error))?)
        } else {
            None
        };

        let mut slot = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: self.output,
            pSample: ManuallyDrop::new(sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        };
        let mut status = 0u32;
        let done = unsafe {
            self.transform
                .ProcessOutput(0, std::slice::from_mut(&mut slot), &mut status)
        };
        // SAFETY: os dois campos sao lidos uma vez so, e `slot` nao e usado depois.
        let sample = unsafe {
            ManuallyDrop::drop(&mut slot.pEvents);
            ManuallyDrop::take(&mut slot.pSample)
        };
        match done {
            Ok(()) => {}
            Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                // O encoder quer confirmar o proprio formato de saida antes do
                // primeiro quadro. Aceito como veio; a saida volta num evento novo.
                unsafe {
                    self.transform
                        .GetOutputAvailableType(self.output, 0)
                        .and_then(|kind| self.transform.SetOutputType(self.output, &kind, 0))
                }
                .map_err(|error| self.failed("mudou de formato", &error))?;
                return Ok(None);
            }
            Err(error) => return Err(self.failed("nao entregou", &error)),
        }
        let Some(sample) = sample else {
            return Ok(None);
        };

        let (payload, time) =
            unsafe { read(&sample) }.map_err(|error| self.failed("saida ilegivel", &error))?;
        // Por tempo, e nao um por um: um encoder pode pular quadro para caber no
        // bitrate, e contar saidas acumularia os pulados para sempre.
        while self
            .inside
            .front()
            .is_some_and(|(at, _)| *at <= time + ROUNDING)
        {
            self.inside.pop_front();
        }
        Ok(self
            .sets
            .complete(payload)
            .map(|unit| Encoded { unit, time }))
    }
}

unsafe fn read(sample: &IMFSample) -> windows::core::Result<(Vec<u8>, i64)> {
    unsafe {
        let time = sample.GetSampleTime()?;
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut data = std::ptr::null_mut();
        let mut length = 0u32;
        buffer.Lock(&mut data, None, Some(&mut length))?;
        let payload = if data.is_null() {
            Vec::new()
        } else {
            std::slice::from_raw_parts(data, length as usize).to_vec()
        };
        buffer.Unlock()?;
        Ok((payload, time))
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // Encoder de placa e recurso contado: a NVIDIA limita sessoes por maquina,
        // e soltar so a referencia deixa a sessao presa ate o processo sair.
        unsafe {
            let _ = self.activate.ShutdownObject();
        }
    }
}

//! The path where the picture never leaves the graphics card (ADR-0043).
//!
//! Capture, colour conversion, scaling and H.264 all happen on the GPU; what
//! reaches system memory is the finished bitstream, a few kilobytes per frame.
//! The CPU path in `capture.rs` stays whole and is what runs whenever this one
//! cannot — `prepare` is what decides, and it decides by actually encoding.

mod blit;
mod encoder;
mod h264;
mod wgc;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use livekit::webrtc::video_frame::{EncodedFrameType, EncodedVideoCodec, EncodedVideoFrame};
use livekit::webrtc::video_source::native::NativeVideoSource;
use livekit::webrtc::video_source::VideoResolution;
use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_FLAG_DO_NOT_WAIT, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
    DXGI_ERROR_WAS_STILL_DRAWING,
};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::Media::MediaFoundation::{MFShutdown, MFStartup, MFSTARTUP_FULL, MF_VERSION};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
};

use crate::capture::{fit, Capture, Size, SourceKind};
use blit::{Blitter, Pixels};
use encoder::{since, Encoded, Encoder, ROUNDING};
use wgc::Target;

/// NV12 textures in rotation. The encoder reads them after `submit` returns, so
/// one being read must not be the one being written.
const TEXTURES: usize = 6;
/// An unchanged picture is still sent this often.
///
/// Uma tela parada nao gera captura, mas alguem que entra precisa receber um
/// quadro — e o pedido de quadro-chave so nos alcanca quando mandamos algum.
const REPEAT_EVERY: Duration = Duration::from_millis(100);
/// Between checks on an encoder that is working on a frame.
const POLL_EVERY: Duration = Duration::from_millis(2);
/// Several viewers joining at once ask for a keyframe each; one serves them all.
const KEYFRAME_GAP: Duration = Duration::from_millis(300);
/// How long a new window size has to hold before the encoder follows it.
const SETTLE: Duration = Duration::from_secs(1);
/// The whole trial, from opening the device to the second keyframe.
const PREPARE_WITHIN: Duration = Duration::from_secs(6);
const WARM_UP_WITHIN: Duration = Duration::from_secs(2);
/// Before the first estimate from the network arrives.
const START_BITRATE: u64 = 2_500_000;

#[derive(Debug, Clone, thiserror::Error)]
pub enum GpuError {
    #[error("esta maquina nao oferece {0}")]
    Missing(&'static str),
    #[error("{0}")]
    Failed(String),
    #[error("a placa de video demorou demais para responder")]
    TimedOut,
}

impl GpuError {
    fn at(what: &str, error: &windows::core::Error) -> Self {
        Self::Failed(format!("{what}: {error}"))
    }
}

/// Why a running capture ended by itself.
#[derive(Debug)]
pub enum Lost {
    /// The window was closed or the monitor unplugged. Nothing is wrong here.
    Source,
    /// This path stopped working, and the next share should take the other one.
    Broken(GpuError),
}

type OnLost = Box<dyn Fn(Lost) + Send>;

struct Start {
    sink: NativeVideoSource,
    preview: Option<crate::preview::Tap>,
    watched: Arc<AtomicBool>,
    on_lost: OnLost,
}

/// A capture proven to work, waiting for somewhere to send its frames.
///
/// Two steps because the codec is part of the publication: whether H.264 comes
/// out of this machine has to be known before the track exists. Dropping it
/// without starting ends the thread.
pub struct Prepared {
    start: Sender<Start>,
    stop: Arc<AtomicBool>,
    produced: Arc<AtomicU64>,
    delivered: Arc<AtomicU64>,
    thread: std::thread::JoinHandle<()>,
    /// What Windows calls the encoder.
    pub encoder: String,
}

/// Opens the whole path for one source and encodes through it.
///
/// Blocks for up to `PREPARE_WITHIN`; call it off the async runtime.
pub fn prepare(
    kind: SourceKind,
    source_id: u64,
    max: Size,
    fps: u32,
    max_bitrate: u64,
) -> Result<Prepared, GpuError> {
    let stop = Arc::new(AtomicBool::new(false));
    let produced = Arc::new(AtomicU64::new(0));
    let delivered = Arc::new(AtomicU64::new(0));
    let (start, started) = channel::<Start>();
    let (ready, outcome) = channel::<Result<String, GpuError>>();

    let job = Job {
        fps: fps.max(1),
        max,
        max_bitrate,
        stop: Arc::clone(&stop),
        produced: Arc::clone(&produced),
        delivered: Arc::clone(&delivered),
    };
    // Tudo numa thread so, do primeiro ao ultimo objeto: nada de COM atravessa.
    let thread = std::thread::Builder::new()
        .name("ldktela-gpu".into())
        .spawn(move || run(kind, source_id, &job, &ready, &started))
        .map_err(|error| GpuError::Failed(format!("thread: {error}")))?;

    match outcome.recv_timeout(PREPARE_WITHIN) {
        Ok(Ok(encoder)) => Ok(Prepared {
            start,
            stop,
            produced,
            delivered,
            thread,
            encoder,
        }),
        Ok(Err(error)) => Err(error),
        Err(RecvTimeoutError::Timeout) => {
            stop.store(true, Ordering::Relaxed);
            Err(GpuError::TimedOut)
        }
        Err(RecvTimeoutError::Disconnected) => {
            Err(GpuError::Failed("a thread de captura morreu".to_owned()))
        }
    }
}

impl Prepared {
    /// Starts publishing into `sink`, which must be an encoded source.
    ///
    /// `watched` is what tells the loop that somebody is receiving; while it is
    /// false nothing is converted or encoded.
    pub fn start(
        self,
        sink: NativeVideoSource,
        preview: Option<crate::preview::Tap>,
        watched: Arc<AtomicBool>,
        on_lost: impl Fn(Lost) + Send + 'static,
    ) -> Capture {
        // Se a thread ja tiver morrido o envio falha, e a captura parada aparece
        // no painel como "nenhum quadro" em vez de derrubar quem chamou.
        let _ = self.start.send(Start {
            sink,
            preview,
            watched,
            on_lost: Box::new(on_lost),
        });
        Capture::from_parts(self.stop, self.thread, self.produced, self.delivered)
    }
}

struct Job {
    fps: u32,
    max: Size,
    max_bitrate: u64,
    stop: Arc<AtomicBool>,
    produced: Arc<AtomicU64>,
    delivered: Arc<AtomicU64>,
}

/// COM and Media Foundation on this thread, for as long as this value lives.
struct Platform {
    media: bool,
}

impl Platform {
    fn new() -> Result<Self, GpuError> {
        unsafe {
            // Ja inicializado por outra parte do processo e normal.
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let mut platform = Self { media: false };
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }
            .map_err(|error| GpuError::at("iniciando o Media Foundation", &error))?;
        platform.media = true;
        Ok(platform)
    }
}

impl Drop for Platform {
    fn drop(&mut self) {
        unsafe {
            if self.media {
                let _ = MFShutdown();
            }
            CoUninitialize();
        }
    }
}

fn run(
    kind: SourceKind,
    source_id: u64,
    job: &Job,
    ready: &Sender<Result<String, GpuError>>,
    started: &Receiver<Start>,
) {
    // Declarada antes de tudo para ser solta por ultimo.
    let _platform = match Platform::new() {
        Ok(platform) => platform,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    unsafe {
        // Um jogo ocupando todos os nucleos nao pode atrasar uma thread que so
        // acorda para entregar trabalho a placa.
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }
    let mut pipeline = match Pipeline::open(kind, source_id, job) {
        Ok(pipeline) => pipeline,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    if ready.send(Ok(pipeline.encoder.name.clone())).is_err() {
        return;
    }
    // Um erro aqui e o `Prepared` descartado: a publicacao nao aconteceu.
    let Ok(start) = started.recv() else {
        return;
    };
    let lost = pipeline.publish(job, start.sink, start.preview, &start.watched);
    // A captura e o encoder saem antes do aviso: quem o recebe pode querer abrir
    // outro no lugar.
    drop(pipeline);
    if let Some(lost) = lost {
        eprintln!("gpu: a captura terminou ({lost:?})");
        (start.on_lost)(lost);
    }
}

/// The adapters worth trying, the one driving `monitor` first.
///
/// Num notebook com duas placas, a tela costuma pertencer a integrada: capturar
/// e codificar nela evita atravessar quadros entre as duas, e ainda deixa a
/// outra inteira para o jogo.
fn adapters(monitor: HMONITOR) -> Result<Vec<IDXGIAdapter1>, GpuError> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }
        .map_err(|error| GpuError::at("procurando placas de video", &error))?;
    let mut found = Vec::new();
    let mut index = 0;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(index) } {
        index += 1;
        let software = unsafe { adapter.GetDesc1() }
            .is_ok_and(|desc| desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0);
        if software {
            continue;
        }
        let mut output = 0;
        let mut owns = false;
        while let Ok(screen) = unsafe { adapter.EnumOutputs(output) } {
            output += 1;
            owns |= unsafe { screen.GetDesc() }.is_ok_and(|desc| desc.Monitor == monitor);
        }
        found.push((owns, adapter));
    }
    // Ordenacao estavel: entre as que nao sao donas, vale a ordem do Windows.
    found.sort_by_key(|(owns, _)| !*owns);
    Ok(found.into_iter().map(|(_, adapter)| adapter).collect())
}

fn open_device(adapter: &IDXGIAdapter1) -> Result<(ID3D11Device, ID3D11DeviceContext), GpuError> {
    let step = |error: windows::core::Error| GpuError::at("abrindo a placa de video", &error);
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(step)?;
    }
    let (Some(device), Some(context)): (Option<ID3D11Device>, Option<ID3D11DeviceContext>) =
        (device, context)
    else {
        return Err(GpuError::Missing("uma placa de video"));
    };
    // O encoder usa o mesmo device nas threads dele.
    let threads: ID3D11Multithread = context.cast().map_err(step)?;
    unsafe {
        let _ = threads.SetMultithreadProtected(true);
        // Nosso trabalho na GPU e minusculo, e com um jogo a 100% ele esperaria a
        // fila inteira do jogo. Recusado sem privilegio em alguns sistemas; tudo
        // funciona do mesmo jeito, so com mais atraso.
        if let Ok(dxgi) = device.cast::<IDXGIDevice>() {
            let _ = dxgi.SetGPUThreadPriority(7);
        }
    }
    Ok((device, context))
}

struct Pipeline {
    encoder: Encoder,
    /// Cards are tried in order; this is the one that worked.
    adapter: IDXGIAdapter1,
    capture: wgc::Capture,
    blitter: Option<Blitter>,
    textures: Vec<ID3D11Texture2D>,
    /// The texture holding the newest picture.
    current: Option<usize>,
    preview: PreviewReader,
    context: ID3D11DeviceContext,
    device: ID3D11Device,
    /// Zero of every frame time.
    epoch: Instant,
    epoch_us: i64,
}

fn open_encoder(
    adapter: &IDXGIAdapter1,
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    size: Size,
    fps: u32,
    bitrate: u32,
    epoch: Instant,
) -> Result<(Encoder, Vec<ID3D11Texture2D>), GpuError> {
    let luid = unsafe { adapter.GetDesc1() }
        .map_err(|error| GpuError::at("lendo a placa de video", &error))?
        .AdapterLuid;
    let textures = (0..TEXTURES)
        .map(|_| blit::texture(device, size, Pixels::Nv12))
        .collect::<Result<Vec<_>, _>>()?;
    let blank = textures
        .first()
        .ok_or(GpuError::Missing("a textura"))?
        .clone();
    let mut last = GpuError::Missing("um encoder H.264 de hardware");
    for activate in encoder::available(luid)? {
        let handle = activate.clone();
        let tried = Encoder::open(activate, device, size, fps, bitrate).and_then(|mut encoder| {
            warm_up(&mut encoder, &blank, context, epoch)?;
            Ok(encoder)
        });
        match tried {
            Ok(encoder) => return Ok((encoder, textures)),
            Err(error) => {
                eprintln!("gpu: encoder descartado ({error})");
                // Um que falhou no meio da abertura nunca chegou a ter `Drop`.
                unsafe {
                    let _ = handle.ShutdownObject();
                }
                last = error;
            }
        }
    }
    Err(last)
}

/// Encodes blank frames until a keyframe asked for by us comes out.
///
/// Um driver que aceita tudo e nao entrega nada so se descobre assim — e a hora
/// de descobrir e antes de publicar uma trilha H.264. O segundo quadro-chave e
/// o que prova que o pedido e respeitado: sem isso, quem entrasse no meio
/// ficaria olhando preto.
fn warm_up(
    encoder: &mut Encoder,
    blank: &ID3D11Texture2D,
    context: &ID3D11DeviceContext,
    epoch: Instant,
) -> Result<(), GpuError> {
    const ASKED_ON: usize = 3;
    let began = Instant::now();
    let mut asked_at = None;
    let mut sent = 0usize;
    let mut ready = Vec::new();
    while began.elapsed() < WARM_UP_WITHIN {
        encoder.poll(&mut ready)?;
        for encoded in ready.drain(..) {
            // "A partir de": alguns atendem o pedido no quadro seguinte. Um
            // quadro-chave espontaneo nao confunde, porque so viria em segundos.
            if encoded.unit.keyframe
                && asked_at.is_some_and(|asked| encoded.time + ROUNDING >= asked)
                && encoder.knows_parameter_sets()
            {
                return Ok(());
            }
        }
        // Mais do que isto sem resposta e fila sem fim, e nao aquecimento.
        if encoder.ready() && sent < 30 {
            let time = since(epoch);
            let ask = sent == ASKED_ON;
            encoder.submit(blank, time, ask || sent == 0)?;
            if ask {
                asked_at = Some(time);
            }
            sent += 1;
            unsafe { context.Flush() };
        }
        std::thread::sleep(POLL_EVERY);
    }
    Err(GpuError::Failed(format!(
        "{}: nao entregou o quadro-chave pedido",
        encoder.name
    )))
}

impl Pipeline {
    fn open(kind: SourceKind, source_id: u64, job: &Job) -> Result<Self, GpuError> {
        let target = Target::resolve(kind, source_id)?;
        let bitrate = h264::target_bitrate(START_BITRATE, job.max_bitrate)
            .ok_or(GpuError::Missing("bitrate"))?;
        let mut last = GpuError::Missing("uma placa de video");
        for adapter in adapters(target.monitor())? {
            if job.stop.load(Ordering::Relaxed) {
                break;
            }
            match Self::on(adapter, target, job, bitrate) {
                Ok(pipeline) => return Ok(pipeline),
                Err(error) => {
                    eprintln!("gpu: placa descartada ({error})");
                    last = error;
                }
            }
        }
        Err(last)
    }

    fn on(
        adapter: IDXGIAdapter1,
        target: Target,
        job: &Job,
        bitrate: u32,
    ) -> Result<Self, GpuError> {
        let (device, context) = open_device(&adapter)?;
        let capture = wgc::Capture::open(&device, target)?;
        let size = fit(capture.size(), job.max);
        let epoch = Instant::now();
        let epoch_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|now| i64::try_from(now.as_micros()).ok())
            .unwrap_or(0);
        // A conversao e montada ja, para que uma placa sem ela seja recusada aqui
        // e nao no primeiro quadro.
        let blitter = Blitter::new(
            &device,
            &context,
            (capture.size(), Pixels::Bgra),
            (size, Pixels::Nv12),
        )?;
        let (encoder, textures) =
            open_encoder(&adapter, &device, &context, size, job.fps, bitrate, epoch)?;
        Ok(Self {
            encoder,
            adapter,
            capture,
            blitter: Some(blitter),
            textures,
            current: None,
            preview: PreviewReader::default(),
            context,
            device,
            epoch,
            epoch_us,
        })
    }

    /// Runs until stopped. Returns why, when nobody asked.
    fn publish(
        &mut self,
        job: &Job,
        sink: NativeVideoSource,
        mut preview: Option<crate::preview::Tap>,
        watched: &AtomicBool,
    ) -> Option<Lost> {
        match self.frames(job, &sink, &mut preview, watched) {
            Ok(lost) => lost,
            Err(error) => Some(Lost::Broken(error)),
        }
    }

    fn frames(
        &mut self,
        job: &Job,
        sink: &NativeVideoSource,
        preview: &mut Option<crate::preview::Tap>,
        watched: &AtomicBool,
    ) -> Result<Option<Lost>, GpuError> {
        let period = Duration::from_secs_f64(1.0 / f64::from(job.fps));
        let mut next = Instant::now();
        // O que sobrou do aquecimento nao vai para a trilha.
        let mut from = since(self.epoch);
        let mut keyframe = true;
        let mut last_keyframe: Option<Instant> = None;
        let mut last_sent: Option<Instant> = None;
        let mut resizing: Option<(Size, Instant)> = None;
        // Comeca como quem volta de uma pausa: entre o aquecimento e aqui houve uma
        // conexao inteira, e esse tempo nao e o encoder travando.
        let mut idle = true;
        let mut encoded = Vec::new();

        while !job.stop.load(Ordering::Relaxed) {
            if self.capture.is_gone() {
                return Ok(Some(Lost::Source));
            }

            if let Some(rate) = sink.take_rate_control_request() {
                if let Some(target) = h264::target_bitrate(rate.target_bitrate_bps, job.max_bitrate)
                {
                    self.encoder.set_bitrate(target);
                }
            }
            keyframe |= sink.take_keyframe_request();

            // Sem ninguem assistindo o SFU pausa a trilha, e codificar para o
            // vazio gastaria a placa do jogo a toa. O preview continua.
            let wanted = watched.load(Ordering::Relaxed);
            if wanted && idle {
                self.encoder.resume();
                keyframe = true;
            }
            idle = !wanted;
            let previewing = preview.as_mut().is_some_and(|tap| tap.due());

            if (wanted && self.encoder.ready()) || (!wanted && previewing) {
                let fresh = self.convert()?;
                let repeat = last_sent.is_none_or(|at| at.elapsed() >= REPEAT_EVERY);
                let ask = keyframe && last_keyframe.is_none_or(|at| at.elapsed() >= KEYFRAME_GAP);
                if let Some(current) = self.current.filter(|_| wanted && (fresh || repeat || ask)) {
                    let time = since(self.epoch);
                    if let Some(texture) = self.textures.get(current) {
                        self.encoder.submit(texture, time, ask)?;
                    }
                    job.produced.fetch_add(1, Ordering::Relaxed);
                    last_sent = Some(Instant::now());
                    if ask {
                        keyframe = false;
                        last_keyframe = last_sent;
                    }
                }
            }
            if let (Some(tap), Some(texture)) = (
                preview.as_mut(),
                self.current.and_then(|current| self.textures.get(current)),
            ) {
                self.preview
                    .step(&self.device, &self.context, texture, self.encoder.size, tap);
            }

            if let Some(size) = self.settled(job.max, &mut resizing) {
                let bitrate = self.encoder.bitrate();
                match open_encoder(
                    &self.adapter,
                    &self.device,
                    &self.context,
                    size,
                    job.fps,
                    bitrate,
                    self.epoch,
                ) {
                    Ok((encoder, textures)) => {
                        self.encoder = encoder;
                        self.textures = textures;
                        self.current = None;
                        self.blitter = None;
                        self.preview = PreviewReader::default();
                        from = since(self.epoch);
                        keyframe = true;
                        last_keyframe = None;
                    }
                    // O encoder antigo continua servindo, com tarjas. Pior do que
                    // o tamanho certo, e melhor do que cair.
                    Err(error) => eprintln!("gpu: mantendo o tamanho anterior ({error})"),
                }
            }

            next += period;
            let now = Instant::now();
            if next <= now {
                // Ficamos para tras: recomeca em vez de recuperar em rajada.
                next = now;
            }
            loop {
                if !idle {
                    self.encoder.poll(&mut encoded)?;
                }
                for picture in encoded.drain(..) {
                    if picture.time + ROUNDING >= from {
                        self.deliver(sink, &picture);
                        job.delivered.fetch_add(1, Ordering::Relaxed);
                    }
                }
                let left = next.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                // Acordar a cada 2 ms so enquanto ha algo para sair: a espera do
                // relogio inteiro acrescentaria um quadro de atraso.
                std::thread::sleep(if self.encoder.busy() && !idle {
                    left.min(POLL_EVERY)
                } else {
                    left
                });
            }
        }
        Ok(None)
    }

    /// Takes the newest captured frame, if there is one, into the next texture.
    fn convert(&mut self) -> Result<bool, GpuError> {
        let Some(frame) = self.capture.latest()? else {
            return Ok(false);
        };
        if self
            .blitter
            .as_ref()
            .is_none_or(|blitter| blitter.input != frame.full)
        {
            self.blitter = Some(Blitter::new(
                &self.device,
                &self.context,
                (frame.full, Pixels::Bgra),
                (self.encoder.size, Pixels::Nv12),
            )?);
        }
        let slot = self.current.map_or(0, |at| (at + 1) % TEXTURES);
        let (Some(blitter), Some(texture)) = (self.blitter.as_ref(), self.textures.get(slot))
        else {
            return Ok(false);
        };
        blitter.run(&frame.texture, frame.visible, texture)?;
        // Sem isto o comando pode esperar na fila ate o encoder precisar dele.
        unsafe { self.context.Flush() };
        self.current = Some(slot);
        Ok(true)
    }

    /// The size the encoder should move to, once the source stops changing.
    fn settled(&self, max: Size, resizing: &mut Option<(Size, Instant)>) -> Option<Size> {
        let size = fit(self.capture.size(), max);
        if size == self.encoder.size {
            *resizing = None;
            return None;
        }
        match resizing {
            Some((candidate, since)) if *candidate == size => {
                let settled = since.elapsed() >= SETTLE;
                if settled {
                    // Se recusarem este tamanho, a proxima tentativa e so daqui a
                    // muito: abrir um encoder para a transmissao por um instante.
                    *since = Instant::now() + Duration::from_secs(30);
                }
                settled.then_some(size)
            }
            _ => {
                *resizing = Some((size, Instant::now()));
                None
            }
        }
    }

    fn deliver(&self, sink: &NativeVideoSource, picture: &Encoded) {
        let size = self.encoder.size;
        sink.capture_encoded_frame(&EncodedVideoFrame {
            codec: EncodedVideoCodec::H264,
            payload: &picture.unit.payload,
            timestamp_us: self.epoch_us + picture.time / 10,
            frame_type: if picture.unit.keyframe {
                EncodedFrameType::Key
            } else {
                EncodedFrameType::Delta
            },
            resolution: VideoResolution {
                width: size.width,
                height: size.height,
            },
            frame_metadata: None,
        });
    }
}

struct PreviewTextures {
    blitter: Blitter,
    target: ID3D11Texture2D,
    staging: ID3D11Texture2D,
}

/// Brings a reduced copy of the picture back for the local preview (ADR-0030).
///
/// The only pixels that cross the bus on this path: a few per second, already
/// small, and read a tick later so nothing waits for the card.
#[derive(Default)]
struct PreviewReader {
    textures: Option<PreviewTextures>,
    /// The quality of the copy in flight.
    pending: Option<u8>,
    broken: bool,
}

impl PreviewReader {
    fn step(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        picture: &ID3D11Texture2D,
        size: Size,
        tap: &mut crate::preview::Tap,
    ) {
        if self.broken {
            return;
        }
        if let Err(error) = self.advance(device, context, picture, size, tap) {
            // Sem preview a transmissao segue inteira, e o contrario nao vale.
            eprintln!("gpu: preview desligado ({error})");
            self.broken = true;
        }
    }

    fn advance(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        picture: &ID3D11Texture2D,
        size: Size,
        tap: &mut crate::preview::Tap,
    ) -> Result<(), GpuError> {
        if let (Some(quality), Some(textures)) = (self.pending, self.textures.as_ref()) {
            let Some(pixels) = read_back(context, &textures.staging, textures.blitter.output)?
            else {
                return Ok(());
            };
            self.pending = None;
            tap.send(textures.blitter.output, pixels, quality);
        }
        if !tap.due() {
            return Ok(());
        }
        let (target, quality) = tap.claim(size);
        if self
            .textures
            .as_ref()
            .is_none_or(|textures| textures.blitter.output != target)
        {
            self.textures = Some(PreviewTextures {
                blitter: Blitter::new(
                    device,
                    context,
                    (size, Pixels::Nv12),
                    (target, Pixels::Bgra),
                )?,
                target: blit::texture(device, target, Pixels::Bgra)?,
                staging: staging(device, target)?,
            });
        }
        if let Some(textures) = self.textures.as_ref() {
            textures.blitter.run(picture, size, &textures.target)?;
            unsafe {
                context.CopyResource(&textures.staging, &textures.target);
                context.Flush();
            }
            self.pending = Some(quality);
        }
        Ok(())
    }
}

fn staging(device: &ID3D11Device, size: Size) -> Result<ID3D11Texture2D, GpuError> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    let like = blit::texture(device, size, Pixels::Bgra)?;
    unsafe { like.GetDesc(&mut desc) };
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    let mut out = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut out)) }
        .map_err(|error| GpuError::at("criando textura", &error))?;
    out.ok_or(GpuError::Missing("a textura"))
}

/// `None` while the card has not finished the copy.
fn read_back(
    context: &ID3D11DeviceContext,
    staging: &ID3D11Texture2D,
    size: Size,
) -> Result<Option<Vec<u8>>, GpuError> {
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    let map = unsafe {
        context.Map(
            staging,
            0,
            D3D11_MAP_READ,
            D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
            Some(&mut mapped),
        )
    };
    match map {
        Ok(()) => {}
        Err(error) if error.code() == DXGI_ERROR_WAS_STILL_DRAWING => return Ok(None),
        Err(error) => return Err(GpuError::at("lendo o preview", &error)),
    }
    let row = size.width as usize * 4;
    let mut pixels = Vec::with_capacity(row * size.height as usize);
    for line in 0..size.height as usize {
        // SAFETY: o mapeamento cobre `height` linhas de `RowPitch` bytes, e a
        // linha tem pelo menos `row`.
        let source = unsafe {
            std::slice::from_raw_parts(
                (mapped.pData as *const u8).add(line * mapped.RowPitch as usize),
                row,
            )
        };
        pixels.extend_from_slice(source);
    }
    unsafe { context.Unmap(staging, 0) };
    Ok(Some(pixels))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn try_this_machine() -> Result<Prepared, GpuError> {
        let max = Size {
            width: 1920,
            height: 1080,
        };
        prepare(SourceKind::Screen, 0, max, 60, 6_000_000)
    }

    /// The promise the fallback rests on: whatever this machine has, the trial
    /// answers, and answers in time.
    ///
    /// Roda em todo lugar de proposito. No runner do CI nao ha encoder de placa,
    /// e e ali que o caminho do "nao" e exercitado de verdade.
    #[test]
    fn a_machine_that_cannot_encode_in_hardware_says_so_instead_of_hanging() {
        let began = Instant::now();
        match try_this_machine() {
            Ok(prepared) => println!("esta maquina codifica com {}", prepared.encoder),
            Err(error) => println!("esta maquina vai de VP9: {error}"),
        }
        assert!(began.elapsed() < PREPARE_WITHIN + Duration::from_secs(1));
    }

    #[test]
    fn a_window_that_does_not_exist_is_refused() {
        let max = Size {
            width: 1280,
            height: 720,
        };
        assert!(prepare(SourceKind::Window, 0xdead_beef, max, 30, 1_800_000).is_err());
    }

    /// Precisa de placa de video com encoder. Rode a mao, de `desktop/src-tauri`:
    ///
    /// ```text
    /// cargo test --release -- --ignored --nocapture the_graphics_card
    /// ```
    #[test]
    #[ignore]
    fn the_graphics_card_encodes_a_real_screen() {
        let prepared = try_this_machine().expect("esta maquina deveria codificar por hardware");
        println!("encoder: {}", prepared.encoder);
        let capture = prepared.start(
            NativeVideoSource::new_encoded(VideoResolution {
                width: 1920,
                height: 1080,
            }),
            None,
            Arc::new(AtomicBool::new(true)),
            |lost| panic!("a captura caiu: {lost:?}"),
        );
        std::thread::sleep(Duration::from_secs(3));
        let (produced, delivered) = (capture.produced_frames(), capture.delivered_frames());
        capture.stop();
        println!("entregues ao encoder: {produced}; codificados: {delivered}");
        // Uma tela parada repete a 10 por segundo.
        assert!(delivered > 20, "o encoder nao acompanhou");
    }
}

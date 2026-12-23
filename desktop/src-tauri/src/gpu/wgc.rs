//! Screen capture that stays on the graphics card (ADR-0043).
//!
//! Windows.Graphics.Capture, the same API libwebrtc uses for windows — but here
//! the frame is kept as the D3D11 texture it already is, instead of being copied
//! to system memory.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use windows::core::{Interface, BOOL};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D, D3D11_TEXTURE2D_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, MonitorFromWindow, DISPLAY_DEVICEW,
    HDC, HMONITOR, MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

use super::GpuError;
use crate::capture::{Size, SourceKind};

/// One being read and one being filled. More would only add latency.
const FRAMES: i32 = 2;

/// What to capture, in the terms Windows uses.
#[derive(Debug, Clone, Copy)]
pub enum Target {
    Monitor(HMONITOR),
    Window(HWND),
}

impl Target {
    /// Reads the id the picker got from libwebrtc.
    ///
    /// Janela e o proprio `HWND`. Tela e o **indice** em `EnumDisplayDevices`,
    /// mas o libwebrtc ja usou o `HMONITOR` cru noutras versoes; os dois sao
    /// aceitos, e nao se confundem — um indice nunca e um handle valido.
    pub fn resolve(kind: SourceKind, id: u64) -> Result<Self, GpuError> {
        match kind {
            SourceKind::Window => Ok(Self::Window(HWND(id as usize as *mut _))),
            SourceKind::Screen => {
                let handle = HMONITOR(id as usize as *mut _);
                if monitor_name(handle).is_some() {
                    return Ok(Self::Monitor(handle));
                }
                u32::try_from(id)
                    .ok()
                    .and_then(monitor_at)
                    .map(Self::Monitor)
                    .ok_or(GpuError::Missing("o monitor escolhido"))
            }
        }
    }

    /// The monitor it is on, which is what says which card to prefer.
    pub fn monitor(self) -> HMONITOR {
        match self {
            Self::Monitor(monitor) => monitor,
            Self::Window(window) => unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) },
        }
    }
}

fn monitor_name(monitor: HMONITOR) -> Option<[u16; 32]> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    unsafe { GetMonitorInfoW(monitor, &mut info as *mut _ as *mut MONITORINFO) }
        .as_bool()
        .then_some(info.szDevice)
}

unsafe extern "system" fn collect(monitor: HMONITOR, _: HDC, _: *mut RECT, list: LPARAM) -> BOOL {
    // SAFETY: `list` e o `Vec` de `monitor_at`, vivo durante toda a enumeracao,
    // que e sincrona.
    unsafe { (*(list.0 as *mut Vec<HMONITOR>)).push(monitor) };
    true.into()
}

fn monitor_at(index: u32) -> Option<HMONITOR> {
    let mut adapter = DISPLAY_DEVICEW {
        cb: size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };
    unsafe { EnumDisplayDevicesW(None, index, &mut adapter, 0) }
        .as_bool()
        .then_some(())?;
    let mut monitors: Vec<HMONITOR> = Vec::new();
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut monitors as *mut _ as isize),
        )
    };
    monitors
        .into_iter()
        .find(|monitor| monitor_name(*monitor) == Some(adapter.DeviceName))
}

/// One frame, on loan from the capture pool until `done` runs.
pub struct Frame {
    inner: windows::Graphics::Capture::Direct3D11CaptureFrame,
    pub texture: ID3D11Texture2D,
    /// The part of the texture that holds the picture.
    pub visible: Size,
    /// The whole texture, which is what the converter is built for.
    pub full: Size,
}

impl Drop for Frame {
    fn drop(&mut self) {
        let _ = self.inner.Close();
    }
}

pub struct Capture {
    device: IDirect3DDevice,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    item: GraphicsCaptureItem,
    closed_token: i64,
    size: SizeInt32,
    closed: Arc<AtomicBool>,
}

fn side(value: i32) -> u32 {
    u32::try_from(value).unwrap_or(0)
}

impl Capture {
    pub fn open(device: &ID3D11Device, target: Target) -> Result<Self, GpuError> {
        let step = |error: windows::core::Error| GpuError::at("abrindo a captura", &error);
        if !GraphicsCaptureSession::IsSupported().map_err(step)? {
            return Err(GpuError::Missing("a captura por GPU neste Windows"));
        }
        let dxgi: IDXGIDevice = device.cast().map_err(step)?;
        let device: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
            .and_then(|inspectable| inspectable.cast())
            .map_err(step)?;

        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(step)?;
        let item: GraphicsCaptureItem = unsafe {
            match target {
                Target::Monitor(monitor) => interop.CreateForMonitor(monitor),
                Target::Window(window) => interop.CreateForWindow(window),
            }
        }
        .map_err(step)?;

        let closed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&closed);
        let closed_token = item
            .Closed(&TypedEventHandler::new(move |_, _| {
                flag.store(true, Ordering::Relaxed);
                Ok(())
            }))
            .map_err(step)?;

        let size = item.Size().map_err(step)?;
        if size.Width < 2 || size.Height < 2 {
            return Err(GpuError::Missing("imagem na fonte escolhida"));
        }
        // `CreateFreeThreaded`: a versao comum exige um laco de mensagens nesta
        // thread, que nao existe nem precisa existir.
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            FRAMES,
            size,
        )
        .map_err(step)?;
        let session = pool.CreateCaptureSession(&item).map_err(step)?;
        // O ponteiro faz parte do que se quer mostrar, como no caminho de CPU.
        let _ = session.SetIsCursorCaptureEnabled(true);
        // So existe do Windows 11 em diante. No 10 a borda amarela fica, e quem
        // assiste nao a ve.
        let _ = session.SetIsBorderRequired(false);
        session.StartCapture().map_err(step)?;

        Ok(Self {
            device,
            pool,
            session,
            item,
            closed_token,
            size,
            closed,
        })
    }

    /// The window was closed or the monitor unplugged.
    pub fn is_gone(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    pub fn size(&self) -> Size {
        Size {
            width: side(self.size.Width),
            height: side(self.size.Height),
        }
    }

    /// The newest frame since the last call, or `None` when nothing changed.
    pub fn latest(&mut self) -> Result<Option<Frame>, GpuError> {
        let step = |error: windows::core::Error| GpuError::at("lendo a captura", &error);
        let mut newest = None;
        // Uma fila vazia chega como erro com codigo de sucesso, entao "acabou" e
        // "falhou" sao a mesma coisa aqui. Falha de verdade aparece no uso.
        while let Ok(frame) = self.pool.TryGetNextFrame() {
            if let Some(stale) = newest.replace(frame) {
                let _ = stale.Close();
            }
        }
        let Some(inner) = newest else {
            return Ok(None);
        };

        let content = inner.ContentSize().map_err(step)?;
        let access: IDirect3DDxgiInterfaceAccess = inner
            .Surface()
            .and_then(|surface| surface.cast())
            .map_err(step)?;
        let texture: ID3D11Texture2D = unsafe { access.GetInterface() }.map_err(step)?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        let full = Size {
            width: desc.Width,
            height: desc.Height,
        };
        let visible = Size {
            width: side(content.Width).min(full.width),
            height: side(content.Height).min(full.height),
        };
        let frame = Frame {
            inner,
            texture,
            visible,
            full,
        };

        if (content.Width != self.size.Width || content.Height != self.size.Height)
            && content.Width >= 2
            && content.Height >= 2
        {
            // A janela mudou de tamanho: este quadro ainda vem no buffer antigo,
            // os proximos ja no novo.
            self.pool
                .Recreate(
                    &self.device,
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    FRAMES,
                    content,
                )
                .map_err(step)?;
            self.size = content;
        }
        if visible.width < 2 || visible.height < 2 {
            return Ok(None);
        }
        Ok(Some(frame))
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.item.RemoveClosed(self.closed_token);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

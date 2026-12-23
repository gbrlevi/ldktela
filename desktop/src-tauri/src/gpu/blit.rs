//! Colour conversion and scaling on the graphics card (ADR-0043).
//!
//! `ID3D11VideoProcessor` is the fixed-function path every vendor ships for
//! video playback: it turns BGRA into NV12 and resizes in the same pass, and the
//! pixels never leave the card.

use std::mem::ManuallyDrop;

use windows::core::Interface;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext1, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET, D3D11_BIND_VIDEO_ENCODER,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT,
    D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_TYPE,
    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};

use super::GpuError;
use crate::capture::{fit, Size};

/// The only two layouts this path knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pixels {
    /// What the capture delivers and the preview wants.
    Bgra,
    /// What the encoder wants: BT.709, studio range.
    Nv12,
}

impl Pixels {
    fn format(self) -> DXGI_FORMAT {
        match self {
            Self::Bgra => DXGI_FORMAT_B8G8R8A8_UNORM,
            Self::Nv12 => DXGI_FORMAT_NV12,
        }
    }

    fn colour_space(self) -> DXGI_COLOR_SPACE_TYPE {
        match self {
            Self::Bgra => DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
            Self::Nv12 => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
        }
    }
}

/// A texture the video processor can write to.
pub fn texture(
    device: &ID3D11Device,
    size: Size,
    pixels: Pixels,
) -> Result<ID3D11Texture2D, GpuError> {
    let mut desc = D3D11_TEXTURE2D_DESC {
        Width: size.width,
        Height: size.height,
        MipLevels: 1,
        ArraySize: 1,
        Format: pixels.format(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut out = None;
    if pixels == Pixels::Nv12 {
        // Pedido primeiro porque alguns drivers evitam uma copia interna com ele;
        // nem todos aceitam a combinacao, e sem ela o encoder funciona igual.
        desc.BindFlags |= D3D11_BIND_VIDEO_ENCODER.0 as u32;
        if unsafe { device.CreateTexture2D(&desc, None, Some(&mut out)) }.is_ok() {
            if let Some(texture) = out {
                return Ok(texture);
            }
        }
        desc.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
        out = None;
    }
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut out)) }
        .map_err(|error| GpuError::at("criando textura", &error))?;
    out.ok_or(GpuError::Missing("a textura"))
}

/// Where `source` lands inside `frame`, keeping its shape and centred.
///
/// Only matters while a window is being resized: the encoder keeps its size
/// until the new one settles, and the picture sits between bars meanwhile.
pub fn letterbox(source: Size, frame: Size) -> (Size, u32, u32) {
    // `fit` nunca amplia, e aqui ampliar e o certo: a janela que encolheu
    // continua ocupando o quadro.
    let scale = f64::min(
        f64::from(frame.width) / f64::from(source.width.max(1)),
        f64::from(frame.height) / f64::from(source.height.max(1)),
    );
    let grown = Size {
        width: ((f64::from(source.width) * scale).round() as u32).max(2),
        height: ((f64::from(source.height) * scale).round() as u32).max(2),
    };
    let inside = fit(grown, frame);
    // Deslocamento par: o NV12 guarda um croma por bloco 2x2.
    let x = (frame.width.saturating_sub(inside.width) / 2) & !1;
    let y = (frame.height.saturating_sub(inside.height) / 2) & !1;
    (inside, x, y)
}

fn rect(x: u32, y: u32, size: Size) -> RECT {
    RECT {
        left: x as i32,
        top: y as i32,
        right: (x + size.width) as i32,
        bottom: (y + size.height) as i32,
    }
}

/// One conversion, from a fixed input size to a fixed output size.
pub struct Blitter {
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext1,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    pub input: Size,
    pub output: Size,
}

impl Blitter {
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        from: (Size, Pixels),
        to: (Size, Pixels),
    ) -> Result<Self, GpuError> {
        let step = |error: windows::core::Error| GpuError::at("preparando a conversao", &error);
        let device: ID3D11VideoDevice = device.cast().map_err(step)?;
        let context: ID3D11VideoContext1 = context.cast().map_err(step)?;
        let rate = DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: from.0.width,
            InputHeight: from.0.height,
            OutputFrameRate: rate,
            OutputWidth: to.0.width,
            OutputHeight: to.0.height,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        unsafe {
            let enumerator = device
                .CreateVideoProcessorEnumerator(&content)
                .map_err(step)?;
            for (pixels, needed) in [
                (from.1, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT),
                (to.1, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT),
            ] {
                let support = enumerator
                    .CheckVideoProcessorFormat(pixels.format())
                    .map_err(step)?;
                if support & needed.0 as u32 == 0 {
                    return Err(GpuError::Missing("a conversao de cor por hardware"));
                }
            }
            let processor = device.CreateVideoProcessor(&enumerator, 0).map_err(step)?;

            // Desligado: "melhorias" de imagem do driver custam GPU e mudam a cor
            // do que a pessoa esta mostrando.
            context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            context.VideoProcessorSetStreamColorSpace1(&processor, 0, from.1.colour_space());
            context.VideoProcessorSetOutputColorSpace1(&processor, to.1.colour_space());
            context.VideoProcessorSetOutputTargetRect(
                &processor,
                true,
                Some(&rect(0, 0, to.0) as *const _),
            );

            Ok(Self {
                device,
                context,
                enumerator,
                processor,
                input: from.0,
                output: to.0,
            })
        }
    }

    /// Converts the top-left `visible` part of `from` into the whole of `to`.
    pub fn run(
        &self,
        from: &ID3D11Texture2D,
        visible: Size,
        to: &ID3D11Texture2D,
    ) -> Result<(), GpuError> {
        let step = |error: windows::core::Error| GpuError::at("convertendo o quadro", &error);
        let (inside, x, y) = letterbox(visible, self.output);
        unsafe {
            // `FourCC` zero e a fatia zero do unico mip: o que o `Default` da.
            let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut input: Option<ID3D11VideoProcessorInputView> = None;
            self.device
                .CreateVideoProcessorInputView(
                    from,
                    &self.enumerator,
                    &input_desc,
                    Some(&mut input),
                )
                .map_err(step)?;
            let output_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut output: Option<ID3D11VideoProcessorOutputView> = None;
            self.device
                .CreateVideoProcessorOutputView(
                    to,
                    &self.enumerator,
                    &output_desc,
                    Some(&mut output),
                )
                .map_err(step)?;
            let output = output.ok_or(GpuError::Missing("a vista de saida"))?;

            self.context.VideoProcessorSetStreamSourceRect(
                &self.processor,
                0,
                true,
                Some(&rect(0, 0, visible) as *const _),
            );
            self.context.VideoProcessorSetStreamDestRect(
                &self.processor,
                0,
                true,
                Some(&rect(x, y, inside) as *const _),
            );

            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(input),
                ..Default::default()
            };
            let done = self.context.VideoProcessorBlt(
                &self.processor,
                &output,
                0,
                std::slice::from_ref(&stream),
            );
            // O binding nao solta a vista sozinho, e uma por quadro vazando sao
            // 60 por segundo.
            ManuallyDrop::drop(&mut stream.pInputSurface);
            done.map_err(step)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(width: u32, height: u32) -> Size {
        Size { width, height }
    }

    #[test]
    fn a_source_with_the_shape_of_the_frame_fills_it() {
        assert_eq!(
            letterbox(size(3840, 2160), size(1920, 1080)),
            (size(1920, 1080), 0, 0)
        );
        assert_eq!(
            letterbox(size(640, 360), size(1920, 1080)),
            (size(1920, 1080), 0, 0)
        );
    }

    #[test]
    fn a_window_that_changed_shape_is_centred_and_never_spills() {
        for (w, h) in [(500, 1400), (3440, 1440), (333, 777), (1, 1), (4000, 20)] {
            let frame = size(1280, 720);
            let (inside, x, y) = letterbox(size(w, h), frame);
            assert!(x + inside.width <= frame.width, "{w}x{h} vazou na largura");
            assert!(y + inside.height <= frame.height, "{w}x{h} vazou na altura");
            assert_eq!((x % 2, y % 2), (0, 0));
            assert_eq!((inside.width % 2, inside.height % 2), (0, 0));
        }
    }
}

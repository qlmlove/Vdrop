//! Direct2D + DirectWrite 绘制层。
//!
//! 所有坐标都是 96 DPI 下的逻辑像素（DIP），由渲染目标自己按 DPI 放大，
//! 所以布局代码不需要再手工乘缩放系数。

use windows::core::HSTRING;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_IGNORE, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
    D2D_POINT_2F, D2D_RECT_F, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, ID2D1Bitmap,
    D2D1_BITMAP_PROPERTIES,
    D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_FEATURE_LEVEL_DEFAULT, D2D1_HWND_RENDER_TARGET_PROPERTIES, D2D1_PRESENT_OPTIONS_NONE,
    D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE,
    D2D1_ROUNDED_RECT, D2D1_ELLIPSE, ID2D1Factory, ID2D1HwndRenderTarget, ID2D1SolidColorBrush,
};
use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
    WICDecodeMetadataCacheOnLoad,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL,
    DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT, DWRITE_MEASURING_MODE_NATURAL,
    DWRITE_PARAGRAPH_ALIGNMENT, DWRITE_TEXT_ALIGNMENT, DWRITE_TEXT_METRICS, DWRITE_TRIMMING,
    DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP,
    DWRITE_WORD_WRAPPING_WRAP, IDWriteFactory, IDWriteInlineObject, IDWriteTextFormat,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

pub const AL_LEFT: u8 = 0;
pub const AL_CENTER: u8 = 1;
pub const AL_RIGHT: u8 = 2;

pub const VA_TOP: u8 = 0;
pub const VA_MID: u8 = 1;

/// 0xRRGGBB → D2D 颜色
fn color(c: u32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: ((c >> 16) & 0xFF) as f32 / 255.0,
        g: ((c >> 8) & 0xFF) as f32 / 255.0,
        b: (c & 0xFF) as f32 / 255.0,
        a: 1.0,
    }
}

fn rect_of(x: f32, y: f32, w: f32, h: f32) -> D2D_RECT_F {
    D2D_RECT_F { left: x, top: y, right: x + w, bottom: y + h }
}

fn round_of(x: f32, y: f32, w: f32, h: f32, r: f32) -> D2D1_ROUNDED_RECT {
    D2D1_ROUNDED_RECT { rect: rect_of(x, y, w, h), radiusX: r, radiusY: r }
}

/// 只读尺寸，不解像素：用来按图片长宽比排版
pub fn image_size(path: &str) -> Option<(f32, f32)> {
    unsafe {
        let fac: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let dec = fac
            .CreateDecoderFromFilename(
                &HSTRING::from(path),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .ok()?;
        let frame = dec.GetFrame(0).ok()?;
        let mut iw = 0u32;
        let mut ih = 0u32;
        frame.GetSize(&mut iw, &mut ih).ok()?;
        if iw == 0 || ih == 0 {
            return None;
        }
        Some((iw as f32, ih as f32))
    }
}

/// WIC 解一张本地图片，转成 D2D 能吃的 32bpp 预乘位图
unsafe fn decode(
    rt: &ID2D1HwndRenderTarget,
    path: &str,
) -> Option<(ID2D1Bitmap, f32, f32)> {
    let fac: IWICImagingFactory =
        CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
    let dec = fac
        .CreateDecoderFromFilename(
            &HSTRING::from(path),
            None,
            GENERIC_READ,
            WICDecodeMetadataCacheOnLoad,
        )
        .ok()?;
    let frame = dec.GetFrame(0).ok()?;
    let mut iw = 0u32;
    let mut ih = 0u32;
    frame.GetSize(&mut iw, &mut ih).ok()?;
    if iw == 0 || ih == 0 {
        return None;
    }
    // JPEG 出来是 24bpp BGR，D2D 不认，先转 32bpp 预乘
    let conv = fac.CreateFormatConverter().ok()?;
    conv.Initialize(
        &frame,
        &GUID_WICPixelFormat32bppPBGRA,
        WICBitmapDitherTypeNone,
        None,
        0.0,
        WICBitmapPaletteTypeCustom,
    )
    .ok()?;
    let props = D2D1_BITMAP_PROPERTIES {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.0,
        dpiY: 96.0,
    };
    let bmp = rt.CreateBitmapFromWicBitmap(&conv, Some(&props)).ok()?;
    Some((bmp, iw as f32, ih as f32))
}

struct Fmt {
    key: (u32, u8, u8, u8, bool, bool),
    fmt: IDWriteTextFormat,
}

pub struct Canvas {
    factory: ID2D1Factory,
    dwrite: IDWriteFactory,
    rt: Option<ID2D1HwndRenderTarget>,
    hwnd: isize,
    dpi: f32,
    px_w: u32,
    px_h: u32,
    fmts: Vec<Fmt>,
    /// 画过的图：路径 + 位图，避免鼠标一动就重解码整张 JPEG。
    /// 列表里会有好几张缩略图，所以按路径缓存最近几张，而不是只留一张
    imgs: Vec<(String, ID2D1Bitmap)>,
    /// 全局字号系数：界面里所有文字按它在调用点字号的基础上整体放大或缩小
    fscale: f32,
}

impl Canvas {
    pub fn new(hwnd: isize, dpi: f32, px_w: u32, px_h: u32) -> Option<Canvas> {
        unsafe {
            let factory: ID2D1Factory =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).ok()?;
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok()?;
            let mut c = Canvas {
                factory,
                dwrite,
                rt: None,
                hwnd,
                dpi,
                px_w: px_w.max(1),
                px_h: px_h.max(1),
                fmts: Vec::new(),
                imgs: Vec::new(),
                fscale: 1.0,
            };
            c.create_target();
            Some(c)
        }
    }

    unsafe fn create_target(&mut self) {
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_IGNORE,
            },
            dpiX: self.dpi,
            dpiY: self.dpi,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        let hp = D2D1_HWND_RENDER_TARGET_PROPERTIES {
            hwnd: HWND(self.hwnd as *mut core::ffi::c_void),
            pixelSize: D2D_SIZE_U { width: self.px_w, height: self.px_h },
            presentOptions: D2D1_PRESENT_OPTIONS_NONE,
        };
        self.rt = self.factory.CreateHwndRenderTarget(&props, &hp).ok();
        // 换了渲染目标，旧位图就不能用了
        self.imgs.clear();
    }

    pub fn resize(&mut self, px_w: u32, px_h: u32) {
        let w = px_w.max(1);
        let h = px_h.max(1);
        if (w, h) == (self.px_w, self.px_h) && self.rt.is_some() {
            return;
        }
        self.px_w = w;
        self.px_h = h;
        unsafe {
            if let Some(rt) = self.rt.as_ref() {
                if rt.Resize(&D2D_SIZE_U { width: w, height: h }).is_ok() {
                    return;
                }
            }
            self.create_target();
        }
    }

    pub fn set_dpi(&mut self, dpi: f32) {
        self.dpi = dpi;
        unsafe {
            if let Some(rt) = self.rt.as_ref() {
                rt.SetDpi(dpi, dpi);
            }
        }
    }

    pub fn begin(&mut self, bg: u32) -> bool {
        unsafe {
            if self.rt.is_none() {
                self.create_target();
            }
            let Some(rt) = self.rt.as_ref() else { return false };
            rt.BeginDraw();
            let c = color(bg);
            let _ = rt.Clear(Some(&c));
            true
        }
    }

    pub fn end(&mut self) {
        unsafe {
            let Some(rt) = self.rt.as_ref() else { return };
            if rt.EndDraw(None, None).is_err() {
                // 设备丢失（换显示器、休眠唤醒等）：下一帧重建
                self.rt = None;
                self.create_target();
            }
        }
    }

    fn brush(&self, c: u32) -> Option<ID2D1SolidColorBrush> {
        unsafe {
            let rt = self.rt.as_ref()?;
            rt.CreateSolidColorBrush(&color(c), None).ok()
        }
    }

    pub fn fill(&mut self, x: f32, y: f32, w: f32, h: f32, c: u32) {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        unsafe {
            let Some(rt) = self.rt.as_ref() else { return };
            let Some(b) = self.brush(c) else { return };
            let _ = rt.FillRectangle(&rect_of(x, y, w, h), &b);
        }
    }

    /// 半透明填充，铺遮罩用（color() 固定不透明，这里单独给个透明度）
    pub fn fill_alpha(&mut self, x: f32, y: f32, w: f32, h: f32, c: u32, a: f32) {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        unsafe {
            let Some(rt) = self.rt.as_ref() else { return };
            let mut col = color(c);
            col.a = a.clamp(0.0, 1.0);
            let Ok(b) = rt.CreateSolidColorBrush(&col, None) else { return };
            rt.FillRectangle(&rect_of(x, y, w, h), &b);
        }
    }

    /// 把后面的绘制限制在这个矩形里。
    /// 列表宁可露出半行也别留半行空白，露出来的那半行靠它裁齐
    pub fn clip(&mut self, x: f32, y: f32, w: f32, h: f32) {
        unsafe {
            let Some(rt) = self.rt.as_ref() else { return };
            rt.PushAxisAlignedClip(&rect_of(x, y, w, h), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        }
    }

    pub fn unclip(&mut self) {
        unsafe {
            let Some(rt) = self.rt.as_ref() else { return };
            rt.PopAxisAlignedClip();
        }
    }

    pub fn round(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, c: u32) {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        unsafe {
            let Some(rt) = self.rt.as_ref() else { return };
            let Some(b) = self.brush(c) else { return };
            let _ = rt.FillRoundedRectangle(&round_of(x, y, w, h, r), &b);
        }
    }

    pub fn round_line(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, c: u32, sw: f32) {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        unsafe {
            let Some(rt) = self.rt.as_ref() else { return };
            let Some(b) = self.brush(c) else { return };
            let _ = rt.DrawRoundedRectangle(&round_of(x, y, w, h, r), &b, sw, None);
        }
    }

    pub fn line(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, c: u32, sw: f32) {
        unsafe {
            let Some(rt) = self.rt.as_ref() else { return };
            let Some(b) = self.brush(c) else { return };
            let _ = rt.DrawLine(D2D_POINT_2F { x: x1, y: y1 }, D2D_POINT_2F { x: x2, y: y2 }, &b, sw, None);
        }
    }

    pub fn circle(&mut self, cx: f32, cy: f32, r: f32, c: u32) {
        unsafe {
            let Some(rt) = self.rt.as_ref() else { return };
            let Some(b) = self.brush(c) else { return };
            let e = D2D1_ELLIPSE { point: D2D_POINT_2F { x: cx, y: cy }, radiusX: r, radiusY: r };
            let _ = rt.FillEllipse(&e, &b);
        }
    }

    fn format(
        &mut self,
        size: f32,
        bold: bool,
        align: u8,
        valign: u8,
        wrap: bool,
        ellipsis: bool,
    ) -> Option<IDWriteTextFormat> {
        let key = (size.to_bits(), align, valign, if bold { 1 } else { 0 }, wrap, ellipsis);
        if let Some(f) = self.fmts.iter().find(|f| f.key == key) {
            return Some(f.fmt.clone());
        }
        unsafe {
            let family = HSTRING::from("Microsoft YaHei UI");
            let f = self
                .dwrite
                .CreateTextFormat(
                    &family,
                    None,
                    DWRITE_FONT_WEIGHT(if bold { 600 } else { 400 }),
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    &HSTRING::from("zh-CN"),
                )
                .ok()?;
            let ta = match align {
                AL_CENTER => DWRITE_TEXT_ALIGNMENT(2),
                AL_RIGHT => DWRITE_TEXT_ALIGNMENT(1),
                _ => DWRITE_TEXT_ALIGNMENT(0),
            };
            let _ = f.SetTextAlignment(ta);
            let pa = if valign == VA_MID {
                DWRITE_PARAGRAPH_ALIGNMENT(2)
            } else {
                DWRITE_PARAGRAPH_ALIGNMENT(0)
            };
            let _ = f.SetParagraphAlignment(pa);
            let _ = f.SetWordWrapping(if wrap { DWRITE_WORD_WRAPPING_WRAP } else { DWRITE_WORD_WRAPPING_NO_WRAP });
            if ellipsis {
                if let Ok(sign) = self.dwrite.CreateEllipsisTrimmingSign(&f) {
                    let trim = DWRITE_TRIMMING {
                        granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                        delimiter: 0,
                        delimiterCount: 0,
                    };
                    let sign: IDWriteInlineObject = sign;
                    let _ = f.SetTrimming(&trim, &sign);
                }
            }
            self.fmts.push(Fmt { key, fmt: f.clone() });
            Some(f)
        }
    }

    /// 设置里选的字号档位，作用到之后所有文字
    pub fn set_fscale(&mut self, s: f32) {
        self.fscale = if s > 0.2 && s < 3.0 { s } else { 1.0 };
    }

    #[allow(clippy::too_many_arguments)]
    pub fn text(
        &mut self,
        s: &str,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        size: f32,
        bold: bool,
        c: u32,
        align: u8,
        valign: u8,
        wrap: bool,
        ellipsis: bool,
    ) {
        if s.is_empty() || w <= 0.0 {
            return;
        }
        let size = size * self.fscale;
        unsafe {
            let Some(f) = self.format(size, bold, align, valign, wrap, ellipsis) else { return };
            let Some(rt) = self.rt.as_ref() else { return };
            let Some(b) = self.brush(c) else { return };
            let wide: Vec<u16> = s.encode_utf16().collect();
            let _ = rt.DrawText(
                &wide,
                &f,
                &rect_of(x, y, w, h),
                &b,
                windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_NONE,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }

    /// 按给定宽度换行后文字需要的高度（用于自适应行高的卡片）。
    pub fn wrap_h(&mut self, s: &str, size: f32, bold: bool, w: f32) -> f32 {
        let size = size * self.fscale;
        let fallback = size * 1.36;
        if s.is_empty() || w <= 0.0 {
            return fallback;
        }
        unsafe {
            let Some(f) = self.format(size, bold, AL_LEFT, VA_TOP, true, false) else { return fallback };
            let wide: Vec<u16> = s.encode_utf16().collect();
            let Ok(layout) = self.dwrite.CreateTextLayout(&wide, &f, w, 4000.0) else { return fallback };
            let mut m = DWRITE_TEXT_METRICS::default();
            if layout.GetMetrics(&mut m).is_err() || m.height <= 0.0 {
                return fallback;
            }
            m.height
        }
    }

    /// 把一张本地图片等比铺满给定矩形（居中裁切）。解不开就返回 false，调用方自己画占位
    pub fn image(&mut self, path: &str, x: f32, y: f32, w: f32, h: f32) -> bool {
        if w <= 0.0 || h <= 0.0 {
            return false;
        }
        unsafe {
            let Some(rt) = self.rt.as_ref() else { return false };
            // 同一张图反复重绘（鼠标划过就重画）不必重解码
            let cached = self
                .imgs
                .iter()
                .find(|(p, _)| p == path)
                .map(|(_, b)| b.clone());
            let (bmp, iw, ih) = match cached {
                Some(b) => {
                    let sz = b.GetPixelSize();
                    (b, sz.width as f32, sz.height as f32)
                }
                None => {
                    let Some((b, iw, ih)) = decode(rt, path) else { return false };
                    // 只留最近 12 张，够一屏缩略图用
                    if self.imgs.len() >= 12 {
                        self.imgs.remove(0);
                    }
                    self.imgs.push((path.to_string(), b.clone()));
                    (b, iw, ih)
                }
            };
            let (sw, sh) = (iw as f32, ih as f32);
            if sw <= 0.0 || sh <= 0.0 {
                return false;
            }
            let scale = (w / sw).max(h / sh);
            let (cw, ch) = (w / scale, h / scale);
            let (sx, sy) = ((sw - cw) / 2.0, (sh - ch) / 2.0);
            let dest = rect_of(x, y, w, h);
            let src = D2D_RECT_F { left: sx, top: sy, right: sx + cw, bottom: sy + ch };
            let _ = rt.DrawBitmap(
                &bmp,
                Some(&dest),
                1.0,
                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                Some(&src),
            );
        }
        true
    }

    pub fn right(&mut self, s: &str, x: f32, y: f32, w: f32, h: f32, size: f32, bold: bool, c: u32) {
        self.text(s, x, y, w, h, size, bold, c, AL_RIGHT, VA_MID, false, true);
    }

    pub fn left(&mut self, s: &str, x: f32, y: f32, w: f32, h: f32, size: f32, bold: bool, c: u32) {
        self.text(s, x, y, w, h, size, bold, c, AL_LEFT, VA_MID, false, true);
    }

    pub fn center(&mut self, s: &str, x: f32, y: f32, w: f32, h: f32, size: f32, bold: bool, c: u32) {
        self.text(s, x, y, w, h, size, bold, c, AL_CENTER, VA_MID, false, true);
    }
}

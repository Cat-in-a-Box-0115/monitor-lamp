// DXGI desktop duplication downscales on the GPU. GDI is the fallback.

use crate::capture::{dominant, Sample};

trait Source {
    fn sample(&mut self) -> Result<Sample, ()>;
}

mod dxgi {
    use super::{dominant, Sample, Source};
    use windows::core::Interface;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::*;

    pub struct Duplication {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        output: IDXGIOutput1,
        dup: Option<IDXGIOutputDuplication>,
        mip: ID3D11Texture2D,
        srv: ID3D11ShaderResourceView,
        staging: ID3D11Texture2D,
        level: u32,
        small: (u32, u32),
        buf: Vec<u8>,
    }

    impl Duplication {
        pub fn new() -> windows::core::Result<Self> {
            unsafe {
                let mut device = None;
                let mut context = None;
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )?;
                let device: ID3D11Device = device.unwrap();
                let context = context.unwrap();

                // The main screen is the output at the desktop origin
                let adapter = device.cast::<IDXGIDevice>()?.GetAdapter()?;
                let mut output = None;
                let mut i = 0;
                while let Ok(o) = adapter.EnumOutputs(i) {
                    let d = o.GetDesc()?;
                    if output.is_none() || (d.DesktopCoordinates.left == 0 && d.DesktopCoordinates.top == 0) {
                        output = Some((o, d));
                    }
                    i += 1;
                }
                let (output, desc) = output.ok_or_else(windows::core::Error::empty)?;
                let output: IDXGIOutput1 = output.cast()?;
                let (w, h) = (
                    (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left) as u32,
                    (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top) as u32,
                );

                // Full-size texture with a mip chain; the GPU averages it down
                let mut tex_desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 0,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32,
                };
                let mut mip = None;
                device.CreateTexture2D(&tex_desc, None, Some(&mut mip))?;
                let mip = mip.unwrap();
                let mut srv = None;
                device.CreateShaderResourceView(&mip, None, Some(&mut srv))?;

                // Read back the first level that is at most ~160 pixels wide
                let mut level = 0;
                while (w >> level) > 160 && (h >> level) > 16 {
                    level += 1;
                }
                let small = ((w >> level).max(1), (h >> level).max(1));
                tex_desc.Width = small.0;
                tex_desc.Height = small.1;
                tex_desc.MipLevels = 1;
                tex_desc.Usage = D3D11_USAGE_STAGING;
                tex_desc.BindFlags = 0;
                tex_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                tex_desc.MiscFlags = 0;
                let mut staging = None;
                device.CreateTexture2D(&tex_desc, None, Some(&mut staging))?;

                let mut me = Duplication {
                    device,
                    context,
                    output,
                    dup: None,
                    mip,
                    srv: srv.unwrap(),
                    staging: staging.unwrap(),
                    level,
                    small,
                    buf: Vec::new(),
                };
                me.duplicate()?;
                Ok(me)
            }
        }

        fn duplicate(&mut self) -> windows::core::Result<()> {
            self.dup = None;
            self.dup = Some(unsafe { self.output.DuplicateOutput(&self.device)? });
            Ok(())
        }

        fn grab(&mut self) -> windows::core::Result<Option<Sample>> {
            let dup = match &self.dup {
                Some(d) => d.clone(),
                None => {
                    self.duplicate()?;
                    self.dup.clone().unwrap()
                }
            };
            unsafe {
                let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut res = None;
                match dup.AcquireNextFrame(0, &mut info, &mut res) {
                    Ok(()) => {}
                    Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(Some(Sample::Same)),
                    Err(e) => {
                        // Mode change, secure desktop (UAC), etc.: start over
                        self.dup = None;
                        return Err(e);
                    }
                }
                // Only the mouse moved: the picture is the same
                if info.LastPresentTime == 0 {
                    let _ = dup.ReleaseFrame();
                    return Ok(Some(Sample::Same));
                }
                let frame: ID3D11Texture2D = res.unwrap().cast()?;
                let mut fd = D3D11_TEXTURE2D_DESC::default();
                frame.GetDesc(&mut fd);
                if fd.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
                    let _ = dup.ReleaseFrame();
                    return Ok(None); // e.g. HDR: use GDI instead
                }
                self.context.CopySubresourceRegion(&self.mip, 0, 0, 0, 0, &frame, 0, None);
                let _ = dup.ReleaseFrame();
                self.context.GenerateMips(&self.srv);
                self.context.CopySubresourceRegion(&self.staging, 0, 0, 0, 0, &self.mip, self.level, None);
                let mut map = D3D11_MAPPED_SUBRESOURCE::default();
                self.context.Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
                let (w, h) = (self.small.0 as usize, self.small.1 as usize);
                let stride = map.RowPitch as usize;
                let src = std::slice::from_raw_parts(map.pData as *const u8, stride * h);
                self.buf.clear();
                self.buf.extend_from_slice(src);
                self.context.Unmap(&self.staging, 0);
                Ok(Some(dominant(&self.buf, w, h, stride)))
            }
        }
    }

    impl Source for Duplication {
        fn sample(&mut self) -> Result<Sample, ()> {
            match self.grab() {
                Ok(Some(s)) => Ok(s),
                Ok(None) => Err(()),
                // Lost access (e.g. UAC prompt): report "no change" and retry next frame
                Err(_) => Ok(Sample::Same),
            }
        }
    }
}

mod gdi {
    use super::{dominant, Sample, Source};
    use windows_sys::Win32::Graphics::Gdi::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

    const W: i32 = 160;
    const H: i32 = 90;

    pub struct Gdi {
        screen: HDC,
        mem: HDC,
        bmp: HBITMAP,
        old: HGDIOBJ,
        bits: *const u8,
    }

    impl Gdi {
        pub fn new() -> Option<Gdi> {
            unsafe {
                let screen = GetDC(std::ptr::null_mut());
                if screen.is_null() {
                    return None;
                }
                let mem = CreateCompatibleDC(screen);
                if mem.is_null() {
                    ReleaseDC(std::ptr::null_mut(), screen);
                    return None;
                }
                let mut bi: BITMAPINFO = std::mem::zeroed();
                bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
                bi.bmiHeader.biWidth = W;
                bi.bmiHeader.biHeight = -H; // top-down
                bi.bmiHeader.biPlanes = 1;
                bi.bmiHeader.biBitCount = 32;
                let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
                let bmp = CreateDIBSection(mem, &bi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
                let old = if bmp.is_null() || bits.is_null() {
                    std::ptr::null_mut()
                } else {
                    SelectObject(mem, bmp)
                };
                if old.is_null() {
                    if !bmp.is_null() {
                        DeleteObject(bmp);
                    }
                    DeleteDC(mem);
                    ReleaseDC(std::ptr::null_mut(), screen);
                    return None;
                }
                // Point sampling: averaging the whole screen (HALFTONE) costs far more
                SetStretchBltMode(mem, COLORONCOLOR);
                Some(Gdi { screen, mem, bmp, old, bits: bits as *const u8 })
            }
        }
    }

    impl Source for Gdi {
        fn sample(&mut self) -> Result<Sample, ()> {
            let px = unsafe {
                let (sw, sh) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
                StretchBlt(self.mem, 0, 0, W, H, self.screen, 0, 0, sw, sh, SRCCOPY);
                GdiFlush();
                std::slice::from_raw_parts(self.bits, (W * H * 4) as usize)
            };
            Ok(dominant(px, W as usize, H as usize, W as usize * 4))
        }
    }

    impl Drop for Gdi {
        fn drop(&mut self) {
            unsafe {
                SelectObject(self.mem, self.old);
                DeleteObject(self.bmp);
                DeleteDC(self.mem);
                ReleaseDC(std::ptr::null_mut(), self.screen);
            }
        }
    }
}

pub(crate) struct Capture(Box<dyn Source>);

impl Capture {
    pub fn new() -> Result<Self, String> {
        match dxgi::Duplication::new() {
            Ok(d) => Ok(Self(Box::new(d))),
            Err(e) => {
                crate::logging::log(&format!("screen sync: desktop duplication unavailable ({e}), using GDI"));
                gdi::Gdi::new().map(|g| Self(Box::new(g)))
                    .ok_or_else(|| "Screen capture is unavailable.".into())
            }
        }
    }

    pub fn sample(&mut self) -> Result<Sample, String> {
        match self.0.sample() {
            Ok(sample) => Ok(sample),
            Err(()) => {
                crate::logging::log("screen sync: switching to GDI capture");
                if let Some(g) = gdi::Gdi::new() {
                    self.0 = Box::new(g);
                }
                Ok(Sample::Same)
            }
        }
    }
}

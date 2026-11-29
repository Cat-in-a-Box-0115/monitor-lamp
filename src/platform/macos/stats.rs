use detent::protocol::Msg;
use std::ffi::CStr;

extern "C" {
    fn detent_cpu_ticks(idle: *mut u64, total: *mut u64) -> bool;
    fn detent_ram_percent() -> i32;
}

pub struct Sampler {
    last_cpu: Option<(u64, u64)>,
    host: String,
}

impl Sampler {
    pub fn new() -> Self {
        let mut name = [0; 256];
        let host = unsafe {
            if libc::gethostname(name.as_mut_ptr(), name.len()) == 0 {
                name[255] = 0;
                CStr::from_ptr(name.as_ptr()).to_string_lossy().split('.').next().unwrap_or_default().into()
            } else {
                String::new()
            }
        };
        Self { last_cpu: None, host }
    }

    pub fn sample(&mut self) -> Msg {
        let (mut idle, mut total) = (0, 0);
        let cpu_pct = unsafe { detent_cpu_ticks(&mut idle, &mut total) }.then(|| {
            let (last_idle, last_total) = self.last_cpu.replace((idle, total))?;
            let elapsed = total.checked_sub(last_total).filter(|&ticks| ticks != 0)?;
            let busy = elapsed.saturating_sub(idle.saturating_sub(last_idle));
            Some((busy * 100 / elapsed) as u8)
        }).flatten();
        Msg::PcStats {
            cpu_pct,
            cpu_c: None,
            gpu_pct: None,
            gpu_c: None,
            ram_pct: u8::try_from(unsafe { detent_ram_percent() }).ok(),
            host: self.host.clone(),
        }
    }
}

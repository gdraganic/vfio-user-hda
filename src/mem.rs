// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Goran Draganić

//! Guest RAM as the VMM shares it: every vfio-user DMA_MAP carries a memfd and
//! an offset, which this process maps MAP_SHARED so it reads and writes the very
//! pages the guest sees.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::ptr;

struct Region {
    gpa: u64,
    size: u64,
    host: *mut u8,
    /// Owned regions were mmapped here and are unmapped on drop; test regions
    /// borrow a buffer.
    owned: bool,
}

#[derive(Default)]
pub struct GuestMem {
    regions: Vec<Region>,
}

// SAFETY: the raw pointers address MAP_SHARED mappings owned by this struct;
// every access goes through the device mutex.
unsafe impl Send for GuestMem {}

impl GuestMem {
    pub fn map(&mut self, gpa: u64, size: u64, offset: u64, fd: Option<File>) -> io::Result<()> {
        let Some(fd) = fd else {
            // A region without an fd cannot be accessed from this process (the
            // VMM would have to proxy DMA_READ/DMA_WRITE, which it does not).
            log::warn!("dma_map without fd: gpa={gpa:#x} size={size:#x}; region not accessible");
            return Ok(());
        };
        // SAFETY: mapping a VMM-provided memfd range; the result is checked.
        let host = unsafe {
            libc::mmap(
                ptr::null_mut(),
                size as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                offset as libc::off_t,
            )
        };
        if host == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        log::info!("dma_map gpa={gpa:#x} size={size:#x} offset={offset:#x}");
        self.regions.push(Region {
            gpa,
            size,
            host: host as *mut u8,
            owned: true,
        });
        Ok(())
    }

    pub fn unmap(&mut self, gpa: u64, size: u64) {
        self.regions.retain(|r| {
            let keep = !(r.gpa == gpa && (size == 0 || r.size == size));
            if !keep {
                log::info!("dma_unmap gpa={gpa:#x} size={size:#x}");
                r.release();
            }
            keep
        });
    }

    #[cfg(test)]
    pub fn from_buffer(gpa: u64, buf: &mut [u8]) -> GuestMem {
        GuestMem {
            regions: vec![Region {
                gpa,
                size: buf.len() as u64,
                host: buf.as_mut_ptr(),
                owned: false,
            }],
        }
    }

    fn host(&self, gpa: u64, len: usize) -> Option<*mut u8> {
        let end = gpa.checked_add(len as u64)?;
        self.regions
            .iter()
            .find(|r| gpa >= r.gpa && end <= r.gpa + r.size)
            // SAFETY: the offset is inside the region checked above.
            .map(|r| unsafe { r.host.add((gpa - r.gpa) as usize) })
    }

    /// Copies guest memory into `buf`; false if any byte is unmapped.
    pub fn read(&self, gpa: u64, buf: &mut [u8]) -> bool {
        match self.host(gpa, buf.len()) {
            Some(src) => {
                // SAFETY: src..src+len lies inside one mapped region.
                unsafe { ptr::copy_nonoverlapping(src, buf.as_mut_ptr(), buf.len()) };
                true
            }
            None => false,
        }
    }

    pub fn write(&self, gpa: u64, buf: &[u8]) -> bool {
        match self.host(gpa, buf.len()) {
            Some(dst) => {
                // SAFETY: dst..dst+len lies inside one mapped region.
                unsafe { ptr::copy_nonoverlapping(buf.as_ptr(), dst, buf.len()) };
                true
            }
            None => false,
        }
    }

    pub fn read_u32(&self, gpa: u64) -> Option<u32> {
        let mut b = [0u8; 4];
        self.read(gpa, &mut b).then(|| u32::from_le_bytes(b))
    }

    pub fn write_u32(&self, gpa: u64, v: u32) -> bool {
        self.write(gpa, &v.to_le_bytes())
    }
}

impl Region {
    fn release(&self) {
        if self.owned {
            // SAFETY: host/size are exactly what mmap returned.
            unsafe { libc::munmap(self.host as *mut libc::c_void, self.size as usize) };
        }
    }
}

impl Drop for GuestMem {
    fn drop(&mut self) {
        for r in &self.regions {
            r.release();
        }
    }
}

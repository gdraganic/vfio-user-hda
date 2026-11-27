// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Goran Draganić

//! Type-0 PCI configuration space of an Intel HD Audio controller, as QEMU's
//! `ich9-intel-hda` (8086:293e rev 3) or `intel-hda` (ICH6, 8086:2668 rev 1).
//! Windows' inbox hdaudbus.inf binds either by class (PCI\CC_0403). One 64-bit
//! memory BAR, INTA, HDCTL = HDA mode, and optionally an MSI capability at 0x60
//! (one vector, 64-bit addresses). hdaudbus.inf sets MSISupported=0, so Windows
//! uses INTx unless a registry override enables MSI; Linux uses MSI.

use std::str::FromStr;

pub const CONFIG_SIZE: u64 = 256;
pub const BAR0_SIZE: u32 = 0x4000;

const VENDOR_INTEL: u32 = 0x8086;
const CLASS_HDA: u32 = 0x04_0300;
const SUBSYSTEM: u32 = 0x1100_1af4; // QEMU's subsystem id
const MSI_CAP: usize = 0x60;
const HDCTL: usize = 0x40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Model {
    Ich6,
    Ich9,
}

impl FromStr for Model {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "ich6" => Ok(Model::Ich6),
            "ich9" => Ok(Model::Ich9),
            _ => Err(format!("unknown model {s:?} (ich6, ich9)")),
        }
    }
}

impl Model {
    fn device_rev(self) -> (u32, u32) {
        match self {
            Model::Ich6 => (0x2668, 1),
            Model::Ich9 => (0x293e, 3),
        }
    }
}

pub struct ConfigSpace {
    regs: [u32; 64],
    wmask: [u32; 64],
}

impl ConfigSpace {
    pub fn new(model: Model, msi: bool) -> Self {
        let (device, rev) = model.device_rev();
        let mut regs = [0u32; 64];
        let mut wmask = [0u32; 64];
        regs[0] = (device << 16) | VENDOR_INTEL;
        regs[2] = (CLASS_HDA << 8) | rev;
        regs[4] = 0x4; // memory, 64-bit, not prefetchable
        regs[11] = SUBSYSTEM;
        regs[15] = 0x0000_0100; // interrupt pin INTA, line unassigned
        regs[HDCTL / 4] = 0x01; // HDCTL bit 0: HD Audio (not AC'97) signalling

        wmask[1] = 0x0000_0547; // command: io, mem, master, parity, serr, intx-disable
        wmask[3] = 0x0000_ffff; // cache line size, latency timer
        wmask[4] = !(BAR0_SIZE - 1) & 0xffff_fff0;
        wmask[5] = 0xffff_ffff;
        wmask[15] = 0x0000_00ff; // interrupt line

        if msi {
            regs[1] |= 1 << 20; // status: capability list
            regs[0x34 / 4] = MSI_CAP as u32;
            // id 05, next 0, message control: 64-bit capable, 1 vector
            regs[MSI_CAP / 4] = 0x0080_0005;
            wmask[MSI_CAP / 4] = 0x0071_0000; // MSI enable + multiple message enable
            wmask[MSI_CAP / 4 + 1] = 0xffff_fffc; // address low
            wmask[MSI_CAP / 4 + 2] = 0xffff_ffff; // address high
            wmask[MSI_CAP / 4 + 3] = 0x0000_ffff; // data
        }
        ConfigSpace { regs, wmask }
    }

    pub fn read(&self, offset: u64, data: &mut [u8]) {
        for (i, b) in data.iter_mut().enumerate() {
            let off = offset as usize + i;
            *b = if off < CONFIG_SIZE as usize {
                (self.regs[off / 4] >> ((off % 4) * 8)) as u8
            } else {
                0
            };
        }
    }

    pub fn write(&mut self, offset: u64, data: &[u8]) {
        for (i, &b) in data.iter().enumerate() {
            let off = offset as usize + i;
            if off >= CONFIG_SIZE as usize {
                continue;
            }
            let shift = (off % 4) * 8;
            let mask = (self.wmask[off / 4] >> shift) & 0xff;
            let reg = &mut self.regs[off / 4];
            let old = (*reg >> shift) & 0xff;
            let new = (old & !mask) | (u32::from(b) & mask);
            *reg = (*reg & !(0xff << shift)) | (new << shift);
        }
    }

    #[cfg(test)]
    pub fn read_dword(&self, offset: u64) -> u32 {
        let mut b = [0u8; 4];
        self.read(offset, &mut b);
        u32::from_le_bytes(b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar0_sizes_as_64bit_16k() {
        let mut c = ConfigSpace::new(Model::Ich9, false);
        c.write(0x10, &0xffff_ffffu32.to_le_bytes());
        c.write(0x14, &0xffff_ffffu32.to_le_bytes());
        let lower = c.read_dword(0x10);
        let upper = c.read_dword(0x14);
        assert_eq!(lower & 0x6, 0x4, "64-bit memory BAR");
        let combined = ((u64::from(upper) << 32) | u64::from(lower)) & !0xf;
        assert_eq!(!combined + 1, u64::from(BAR0_SIZE));
    }

    #[test]
    fn models_and_read_only_identity() {
        for (model, id, rev) in [(Model::Ich9, 0x293e_8086, 3), (Model::Ich6, 0x2668_8086, 1)] {
            let mut c = ConfigSpace::new(model, false);
            c.write(0, &[0xff; 4]);
            c.write(8, &[0xff; 4]);
            c.write(0x40, &[0]);
            assert_eq!(c.read_dword(0), id);
            assert_eq!(c.read_dword(8), 0x0403_0000 | rev);
            assert_eq!(c.read_dword(0x3c) >> 8 & 0xff, 1, "INTA");
            assert_eq!(c.read_dword(0x40) & 1, 1, "HDCTL: HDA mode");
            assert_eq!(
                c.read_dword(0x04) & (1 << 20),
                0,
                "no capabilities without MSI"
            );
        }
    }

    #[test]
    fn msi_capability() {
        let mut c = ConfigSpace::new(Model::Ich9, true);
        assert_ne!(c.read_dword(0x04) & (1 << 20), 0);
        assert_eq!(c.read_dword(0x34) & 0xff, 0x60);
        let cap = c.read_dword(0x60);
        assert_eq!(cap & 0xffff, 0x0005, "id MSI, last capability");
        assert_eq!(cap >> 16 & 0x80, 0x80, "64-bit");
        assert_eq!(cap >> 16 & 0x0e, 0, "one vector");
        c.write(0x62, &1u16.to_le_bytes());
        assert_eq!(c.read_dword(0x60) >> 16 & 1, 1, "enable is writable");
        c.write(0x64, &0xfee0_1003u32.to_le_bytes());
        assert_eq!(c.read_dword(0x64), 0xfee0_1000, "address dword aligned");
    }
}

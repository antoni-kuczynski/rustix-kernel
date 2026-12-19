/*
 * Created by Antoni Kuczyński
 * 13/12/2026
 */
use alloc::vec::Vec;
use core::ops::Add;
use core::ptr::{read_volatile, write_volatile};
use spin::{Once};
use x86_64::PhysAddr;
use crate::boot::cpuid::CpuId;
use crate::{kprintln, kprintln_failed, kprintln_ok};
use crate::drivers::acpi::acpi_tables::{acpi_get_sdt_table, ACPISignature};
use crate::drivers::acpi::tables::madt::{Madt, MadtInterruptSourceOverrideInfo, MadtIoApicInfo};
use crate::drivers::apic::apic::LAPIC;
use crate::interrupts::router::{register_handler, RoutedInterruptHandler};
use crate::interrupts::vector::{allocate_vector, free_vector, InterruptVector};
use crate::memory::ioremap::{ioremap_permanent, IoAlloc};
use crate::memory::page_tables::PageSize;
use crate::misc::irq_mutex::IrqMutex;

const IOREDTBL_BASE: u8 = 0x10;
const IOREDTBL_PIN_POLARITY_LOW: u32 = 1 << 13;
const IOREDTBL_TRIGGER_LEVEL: u32 = 1 << 15;
const IOREDTBL_MASKED: u32 = 1 << 16;
const IOREDTBL_DEST_SHIFT: u32 = 24;

const MADT_ISO_POLARITY_MASK: u16 = 0b11;
const MADT_ISO_POLARITY_ACTIVE_LOW: u16 = 0b11;
const MADT_ISO_TRIGGER_SHIFT: u16 = 2;
const MADT_ISO_TRIGGER_MASK: u16 = 0b11;
const MADT_ISO_TRIGGER_LEVEL: u16 = 0b11;

const IOREGSEL_OFFSET: u64 = 0x00;
const IOWIN_OFFSET: u64 = 0x10;

struct IoApic {
    id: u8,
    global_system_interrupt_base: u32,
    mmio: IoAlloc,
}

impl IoApic {
    fn read32(&self, reg: u8) -> u32 {
        unsafe {
            let regsel = self.mmio.virt_addr.add(IOREGSEL_OFFSET).as_mut_ptr::<u32>();
            let iowin = self.mmio.virt_addr.add(IOWIN_OFFSET).as_mut_ptr::<u32>();
            write_volatile(regsel, reg as u32);
            read_volatile(iowin)
        }
    }

    fn write32(&self, reg: u8, value: u32) {
        unsafe {
            let regsel = self.mmio.virt_addr.add(IOREGSEL_OFFSET).as_mut_ptr::<u32>();
            let iowin = self.mmio.virt_addr.add(IOWIN_OFFSET).as_mut_ptr::<u32>();
            write_volatile(regsel, reg as u32);
            write_volatile(iowin, value);
        }
    }

    fn max_redirection_entries(&self) -> u8 {
        (((self.read32(0x01) >> 16) & 0xFF) + 1) as u8
    }

    fn mask_all_pins(&mut self) {
        for pin in 0..self.max_redirection_entries() {
            let reg_low = IOREDTBL_BASE + pin * 2;
            self.write32(reg_low, IOREDTBL_MASKED);
            self.write32(reg_low + 1, 0);
        }
    }

    pub fn set_pin_masked(&mut self, pin: u8, masked: bool) {
        let reg_low = IOREDTBL_BASE + (pin * 2);
        let mut low = self.read32(reg_low);

        if masked {
            low |= IOREDTBL_MASKED;
        } else {
            low &= !IOREDTBL_MASKED;
        }

        self.write32(reg_low, low);
    }

    pub fn set_pin_vector(&mut self, pin: u8, vector: u8) {
        let reg_low = IOREDTBL_BASE + (pin * 2);
        let low = self.read32(reg_low);
        self.write32(reg_low, (low & !0xFF) | vector as u32);
    }

    pub fn write_ioredtbl(
        &mut self,
        pin: u8,
        vector: u8,
        madt_iso_flags: u16,
        dest_apic_id: u8,
        masked: bool,
    ) {
        let mut low: u32 = vector as u32;

        if (madt_iso_flags & MADT_ISO_POLARITY_MASK) == MADT_ISO_POLARITY_ACTIVE_LOW {
            low |= IOREDTBL_PIN_POLARITY_LOW;
        }

        if ((madt_iso_flags >> MADT_ISO_TRIGGER_SHIFT) & MADT_ISO_TRIGGER_MASK) == MADT_ISO_TRIGGER_LEVEL {
            low |= IOREDTBL_TRIGGER_LEVEL;
        }

        if masked {
            low |= IOREDTBL_MASKED;
        }

        let high: u32 = (dest_apic_id as u32) << IOREDTBL_DEST_SHIFT;

        let reg_low = IOREDTBL_BASE + (pin * 2);
        let reg_high = reg_low + 1;

        self.write32(reg_high, high);
        self.write32(reg_low, low);
    }
}

fn resolve_irq_to_gsi(irq: u8, interrupt_source_overrides: &Vec<MadtInterruptSourceOverrideInfo>) -> (u32, u16) {
    for entry in interrupt_source_overrides {
        if entry.bus_source == 0 && entry.irq_source == irq {
            return (entry.global_system_interrupt, entry.flags);
        }
    }

    //when the entry is not found, gsi=irq and we use default flags (active high, edge triggered)
    (irq as u32, 0)
}

fn map_irqs(interrupt_source_overrides: &Vec<MadtInterruptSourceOverrideInfo>) {
    for irq in 0..16 {
        //skip line 2, as it was used to connect legacy slave PIC to master PIC
        if irq == 2 {
            continue;
        }

        let (gsi, flags) = resolve_irq_to_gsi(irq, interrupt_source_overrides);
        let mut io_apics = IO_APICS.lock();

        let mut option_valid_io_apic = None;
        let mut valid_io_apic_index = None;
        for (index, io_apic) in io_apics.iter_mut().enumerate() {
            let base = io_apic.global_system_interrupt_base;
            let max_redirection = io_apic.max_redirection_entries() as u32;

            let is_valid_controller_for_irq = base <= gsi && gsi < base + max_redirection;

            if is_valid_controller_for_irq {
                option_valid_io_apic = Some(io_apic);
                valid_io_apic_index = Some(index);
                break;
            }
        }

        if option_valid_io_apic.is_none() {
            kprintln!(Warn, "[IOAPIC] No valid IOAPIC found for IRQ {}.", irq);
            continue;
        }

        let mut valid_io_apic = option_valid_io_apic.unwrap();
        let id = unsafe { LAPIC.get().unwrap().id() };
        let pin = gsi - valid_io_apic.global_system_interrupt_base;
        let idt_vector = 0x20 + irq; //vectors right after CPU exceptions

        IRQ_TO_IO_APIC.lock()[irq as usize] = Some((valid_io_apic_index.unwrap(), pin as Pin));

        valid_io_apic.write_ioredtbl(
            pin as u8,
            idt_vector,
            flags,
            id,
            true
        );
    }
}

pub fn io_apics_init() {
    let addr = acpi_get_sdt_table(ACPISignature::MADT).expect("No MADT found on the system!");
    let madt = unsafe { Madt::new_from_virt_addr(addr).parse() };

    let io_apics = madt.io_apics;
    for io_apic in io_apics {
        io_apic_init(&io_apic);
    }

    map_irqs(&madt.interrupt_source_overrides);

    kprintln_ok!("Found and enabled all IOAPICs.");
}

fn io_apic_init(io_apic: &MadtIoApicInfo) {
    let mmio_base = PhysAddr::new(io_apic.physical_address as u64);
    let mmio = ioremap_permanent(mmio_base, PageSize::SIZE_4KB, 64);

    let global_system_interrupt_base = io_apic.global_system_interrupt_base;
    let id = io_apic.id;

    let mut io_apic_struct = IoApic {
        id,
        global_system_interrupt_base,
        mmio,
    };

    io_apic_struct.mask_all_pins();
    IO_APICS.lock().push(io_apic_struct);
}

#[derive(Debug)]
pub enum IoApicError {
    NoIoApicPresentForIrq,
    IrqOutsideOfRange,
    NoFreeVector,
    HandlerAlreadyRegistered,
}
pub fn io_apic_set_irq_masked(irq: u8, masked: bool) -> Result<(), IoApicError> {
    if irq > 15 {
        return Err(IoApicError::IrqOutsideOfRange);
    }

    let (io_apic_index, pin) = {
        let lock = IRQ_TO_IO_APIC.lock();
        match lock[irq as usize] {
            None => return Err(IoApicError::NoIoApicPresentForIrq),
            Some(x) => x
        }
    };

    let mut io_apic = &mut IO_APICS.lock()[io_apic_index];
    io_apic.set_pin_masked(pin, masked);
    Ok(())
}

/// Allocates a vector for the legacy IRQ, leaves it masked/unmasked as it was before
pub fn io_apic_register_irq(irq: u8, handler: RoutedInterruptHandler) -> Result<InterruptVector, IoApicError> {
    if irq > 15 {
        return Err(IoApicError::IrqOutsideOfRange);
    }

    let (io_apic_index, pin) = IRQ_TO_IO_APIC.lock()[irq as usize].ok_or(IoApicError::NoIoApicPresentForIrq)?;
    let vector = allocate_vector().ok_or(IoApicError::NoFreeVector)?;
    if !register_handler(vector, handler) {
        free_vector(vector);
        return Err(IoApicError::HandlerAlreadyRegistered);
    }

    let mut io_apics = IO_APICS.lock();
    io_apics[io_apic_index].set_pin_vector(pin, vector.as_u8());
    Ok(vector)
}

type IoApicIndex = usize;
type Pin = u8;

static IO_APICS: IrqMutex<Vec<IoApic>> = IrqMutex::new(Vec::new());
static IRQ_TO_IO_APIC: IrqMutex<[Option<(IoApicIndex, Pin)>; 16]> = IrqMutex::new([None; 16]);
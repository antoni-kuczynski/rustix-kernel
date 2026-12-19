#![allow(dead_code)]
#![allow(unsafe_op_in_unsafe_fn)]
/*
 * Created by Antoni Kuczyński
 * 29/12/2025
 */

/*
==============================================================
    SOURCES:
    https://cdrdv2.intel.com/v1/dl/getContent/868296 - XHCI Intel specification Rev 2.0
==============================================================
 */

//! # Locking
//!
//! The controller is shared as a plain `Arc<XHCI>`; every piece of mutable state inside it
//! sits behind its own [`IrqMutex`]. There is deliberately no lock covering the controller as
//! a whole, so an event ring interrupt never waits for unrelated work such as a transfer
//! submission, and the two interrupters never wait for each other.
//!
//! Locks are always taken in the order below, and one is never held across a call that takes
//! an earlier one:
//!
//! 1. [`XHCI_CONTROLLERS`] (released before the controller itself is used)
//! 2. [`XHCI::ports`]
//! 3. [`XHCI::devices`]
//! 4. a single [`XhciDevice`]
//! 5. [`XHCI::dcbaa`]
//! 6. [`XHCI::commands`]
//!
//! `XhciInterrupter::event_ring` is a leaf held only while draining TRBs into a local batch,
//! never while dispatching them. A `UsbTransferRequest` lock is likewise only held for short
//! field updates and never together with any of the above, so a completion callback cannot
//! deadlock against a submission in progress.

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::arch::x86_64::_mm_mfence;
use core::mem::size_of;
use core::ops::Add;
use core::ptr;
use core::sync::atomic::{compiler_fence, AtomicUsize, Ordering};
use spin::once::Once;
use x86_64::structures::idt::InterruptStackFrame;
use x86_64::{PhysAddr, VirtAddr};
use crate::drivers::apic::apic::{schedule_soon, schedule_with_timeout, timer_lapic_uptime_ms, LAPIC};
use crate::drivers::pci::pci_bar::{BarType, PciBAR};
use crate::drivers::pci::pci_device::PciDeviceInitError::{
    InsufficientMsixVectors, InvalidBarType, XhciControllerNotReadyTimeout,
    XhciControllerResetTimeout, XhciControllerStartTimeout, XhciControllerStopTimeout,
    XhciMsiCapabilityNotFound, Xhci64BitAddressingUnsupported, XhciUnsupportedPageSize,
};
use crate::drivers::pci::pci_device::{PciDevice, PciDeviceInitError, PciDeviceInitializer};
use crate::drivers::pci::pci_io::PciVendor;
use crate::drivers::pci::pci_msi::{MsiCapability, MsixCapability, MsixPBA};
use crate::drivers::pci::*;
use crate::drivers::usb::core::irq_mutex::{IrqGuard, IrqMutex};
use crate::drivers::usb::core::usb_core::{usb_find_device, usb_register_device, usb_unregister_device_by_hardware_id};
use crate::drivers::usb::core::usb_hub::{usb_hub_send_port_reset, UsbDefaultAddressSemaphore};
use crate::drivers::usb::core::usb_transfers::{
    UsbDevice, UsbHostController, UsbTransferRequest, UsbTransferStatus,
};
use crate::drivers::usb::xhci::xhci_context::{Dcbaa, DeviceContext};
use crate::drivers::usb::xhci::xhci_endpoint_context::*;
use crate::drivers::usb::xhci::xhci_ext_cap::XhciPortProtocol::Usb2;
use crate::drivers::usb::xhci::xhci_ext_cap::{parse_xhci_supported_protocols, XhciPortInfo, XhciPortProtocol, XhciPortSpeed};
use crate::drivers::usb::xhci::xhci_input_context::InputContext;
use crate::drivers::usb::xhci::xhci_portsc::PortLinkState::{U0, U3};
use crate::drivers::usb::xhci::xhci_portsc::{PortLinkState, PortStatusControl};
use crate::drivers::usb::xhci::xhci_slot_context::*;
use crate::drivers::usb::xhci::xhci_trb::*;
use crate::drivers::usb::xhci::xhci_trb_ring::{
    xhci_alloc_dma_erst, CommandContext, CommandRing, EventRing, Ring, RingError, ShadowRing,
    TransferRing, TrbRing,
};
use crate::drivers::usb::xhci::*;
use crate::drivers::usb::{UsbBmRequestType, UsbBRequest, WValue};
use crate::drivers::usb::xhci::xhci::XhciDeviceConfigurationState::{Configured, PendingHubConfiguration, PendingSetConfiguration};
use crate::interrupts::router::register_handler_with_context;
use crate::interrupts::vector::InterruptVector;
use crate::{kprintln_ok, kprintln_xhci, kprintln_xhci_debug};
use crate::drivers::usb::core::usb_hub::{Usb2HubDescriptor, Usb3HubDescriptor};
use crate::drivers::usb::core::usb_transfers::UsbTransferStatus::Completed;
use crate::drivers::usb::core::UsbSpeed;
use crate::memory::dir_mapping::physical_to_virtual;
use crate::memory::dma::{dma_alloc_zeroed, DmaAlloc};
use crate::memory::page_tables::PageSize;

const PCI_STATUS_REGISTER: u32 = 0x06;
const PCI_STATUS_CAPABILITIES_LIST: u16 = 1 << 4;
const PCI_CAPABILITY_POINTER_REGISTER: u32 = 0x34;
const PCI_CAPABILITY_ID_MSIX: u8 = 0x11;
const PCI_CAPABILITY_ID_MSI: u8 = 0x05;
const PCI_CAPABILITY_NEXT_POINTER_OFFSET: u32 = 0x01;
const PCI_CAPABILITY_LIST_MAX: usize = 48;
const XHCI_INIT_TIMEOUT_MS: u64 = 1000;
const RUNTIME_BASE_ALIGNMENT_MASK: u64 = !0x1f;
const MAX_SLOTS_MASK: u32 = 0xFF;
const MAX_PORTS_SHIFT: u32 = 24;
const MAX_PORTS_MASK: u32 = 0xFF << MAX_PORTS_SHIFT;
const CONTEXT_SIZE_64_BYTE_FLAG: u32 = 1 << 2;
/// If the controller can use 64 bit addresses
const AC64_FLAG: u32 = 1 << 0;
/// Number of interrupters
const MAX_INTERRUPTERS_SHIFT: u32 = 8;
const MAX_INTERRUPTERS_MASK: u32 = 0x7FF << MAX_INTERRUPTERS_SHIFT;
/// Are 4 KiB pages supported
const PAGESIZE_4KB_FLAG: u32 = 1 << 0;
const DOORBELL_OFFSET_MASK: u32 = !0x3;
const CONTEXT_SIZE_64_BYTES: u32 = 64;
const CONTEXT_SIZE_32_BYTES: u32 = 32;
const COMMAND_RING_RESERVED_BITS: u64 = 0b111111;
const COMMAND_RING_CYCLE_STATE: u64 = 1;
const PRIMARY_INTERRUPTER: u8 = 0;
const TRANSFER_INTERRUPTER: u8 = 1;
const SINGLE_ERST_SEGMENT: u32 = 1;
const ERDP_RESERVED_BITS: u64 = 0xf;
const ERDP_PTR_MASK: u64 = !0xF;
const ERDP_EHB: u64 = 1 << 3;
const XHCI_EXT_CAP_ID_MASK: u32 = 0xFF;
const XHCI_EXT_CAP_NEXT_MASK: u32 = 0xFF00;
const XHCI_EXT_CAP_NEXT_SHIFT: u32 = 8;
const XHCI_EXT_CAP_LEGACY_SUPPORT: u8 = 0x01;
const XHCI_LEGACY_BIOS_OWNED: u32 = 1 << 16;
const XHCI_LEGACY_OS_OWNED: u32 = 1 << 24;
const XHCI_LEGACY_CTLSTS_OFFSET: u64 = 0x04;
const XHCI_LEGACY_CTLSTS_CLEAR: u32 = 0xE000_0000;
const XHCI_LEGACY_HANDOFF_TIMEOUT_MS: u64 = 100;

const MAX_PORT_ENTRIES: usize = 256;
const EVENT_BATCH_TRBS: usize = 32;
const EP0_DCI: u8 = 1;
const MAX_DCI: u8 = 31;

const MAX_EP_HALT_ATTEMPTS: usize = 5;
/// A normal hub port holds the default address for a reset (<= 800 ms limit) and a few commands
const DEFAULT_ADDRESS_TIMEOUT_MS: u64 = 5000;
const COMMAND_TIMEOUT_MS: u64 = 5000;
const CONTROL_TRANSFER_TIMEOUT_MS: u64 = 5000;
/// CRCR bit 2, Command Abort
const COMMAND_RING_ABORT: u64 = 1 << 2;

fn runtime_interrupter_offset(interrupter: u8) -> u64 {
    interrupter as u64 * INTERRUPTER_REGISTER_STRIDE
}

fn first_ext_cap_addr(base: VirtAddr, hccparams1: u32) -> Option<VirtAddr> {
    let ext_cap_offset = (hccparams1 & HCCPARAMS1_XECP_MASK) >> HCCPARAMS1_XECP_SHIFT;
    if ext_cap_offset == 0 {
        None
    } else {
        Some(base.add((ext_cap_offset << 2) as u64))
    }
}

unsafe fn wait_until(
    mut condition: impl FnMut() -> bool,
    timeout_ms: u64,
    timeout_error: PciDeviceInitError,
) -> Result<(), PciDeviceInitError> {
    let start_ms = timer_lapic_uptime_ms();
    loop {
        if condition() {
            return Ok(());
        }
        if timer_lapic_uptime_ms().wrapping_sub(start_ms) >= timeout_ms {
            return Err(timeout_error);
        }
    }
}

unsafe fn xhci_stop_controller(operational_base: VirtAddr) -> Result<(), PciDeviceInitError> {
    let usbcmd = mmio_read::<u32>(operational_base, OP_REG_USBCMD as u64);
    mmio_write::<u32>(
        operational_base,
        OP_REG_USBCMD as u64,
        usbcmd & !USB_CMD_RUN_STOP,
    );

    wait_until(
        || mmio_read::<u32>(operational_base, OP_REG_USBSTS as u64) & XHCI_STATUS_HALTED != 0,
        XHCI_INIT_TIMEOUT_MS,
        XhciControllerStopTimeout,
    )
}

unsafe fn xhci_reset_controller(operational_base: VirtAddr) -> Result<(), PciDeviceInitError> {
    let usbcmd = mmio_read::<u32>(operational_base, OP_REG_USBCMD as u64);
    mmio_write::<u32>(
        operational_base,
        OP_REG_USBCMD as u64,
        usbcmd | USB_CMD_HOST_CONTROLLER_RESET,
    );

    wait_until(
        || {
            mmio_read::<u32>(operational_base, OP_REG_USBCMD as u64) & USB_CMD_HOST_CONTROLLER_RESET
                == 0
        },
        XHCI_INIT_TIMEOUT_MS,
        XhciControllerResetTimeout,
    )?;

    wait_until(
        || {
            mmio_read::<u32>(operational_base, OP_REG_USBSTS as u64) & XHCI_CONTROLLER_NOT_READY
                == 0
        },
        XHCI_INIT_TIMEOUT_MS,
        XhciControllerNotReadyTimeout,
    )
}

unsafe fn xhci_start_controller(operational_base: VirtAddr) -> Result<(), PciDeviceInitError> {
    let usbcmd = mmio_read::<u32>(operational_base, OP_REG_USBCMD as u64);
    mmio_write::<u32>(
        operational_base,
        OP_REG_USBCMD as u64,
        usbcmd | USB_CMD_INTERRUPTER_ENABLE | USB_CMD_RUN_STOP,
    );

    wait_until(
        || mmio_read::<u32>(operational_base, OP_REG_USBSTS as u64) & XHCI_STATUS_HALTED == 0,
        XHCI_INIT_TIMEOUT_MS,
        XhciControllerStartTimeout,
    )
}

unsafe fn xhci_legacy_handoff(first_ext_cap_addr: Option<VirtAddr>) {
    let Some(mut cap_addr) = first_ext_cap_addr else {
        return;
    };

    for _ in 0..256 {
        let header = mmio_read::<u32>(cap_addr, 0);
        let cap_id = (header & XHCI_EXT_CAP_ID_MASK) as u8;
        let next = ((header & XHCI_EXT_CAP_NEXT_MASK) >> XHCI_EXT_CAP_NEXT_SHIFT) as u8;

        if cap_id == XHCI_EXT_CAP_LEGACY_SUPPORT {
            if header & XHCI_LEGACY_BIOS_OWNED != 0 {
                mmio_write::<u32>(cap_addr, 0, header | XHCI_LEGACY_OS_OWNED);

                let start_ms = timer_lapic_uptime_ms();
                loop {
                    let current = mmio_read::<u32>(cap_addr, 0);
                    if current & XHCI_LEGACY_BIOS_OWNED == 0 {
                        break;
                    }

                    if timer_lapic_uptime_ms().wrapping_sub(start_ms)
                        >= XHCI_LEGACY_HANDOFF_TIMEOUT_MS
                    {
                        kprintln_xhci!(Warn, "xHCI legacy handoff timeout: USBLEGSUP={:#010x}", current);
                        break;
                    }
                }
            }

            mmio_write::<u32>(
                cap_addr,
                XHCI_LEGACY_CTLSTS_OFFSET,
                XHCI_LEGACY_CTLSTS_CLEAR,
            );
            return;
        }

        if next == 0 {
            return;
        }

        cap_addr += (next as u64) * 4;
    }

    kprintln_xhci!(Warn, "xHCI legacy handoff: extended capability chain too long");
}

fn xhci_enable_usb3_port_power(operational_base: VirtAddr, supported_protocols: &[XhciPortInfo]) {
    let mut powered_ports = 0usize;

    for port_info in supported_protocols {
        if port_info.protocol != XhciPortProtocol::Usb3 || port_info.port_id == 0 {
            continue;
        }

        let portsc = PortStatusControl::from_port(operational_base, port_info.port_id);
        if portsc.pp_read() {
            continue;
        }

        let mut write = PortStatusControl::write_from_raw(portsc.raw());
        write.pp_write(true);
        write.write_to_port(operational_base, port_info.port_id);
        powered_ports += 1;
    }

    if powered_ports != 0 {
        kprintln_xhci!(Info, "Powered {} USB3 root hub ports", powered_ports);
    }
}

fn find_pci_capability(dev: &PciDevice, capability_id: u8) -> Option<u8> {
    let status = dev.pci_read16(PCI_STATUS_REGISTER);
    if status & PCI_STATUS_CAPABILITIES_LIST == 0 {
        return None;
    }

    let mut current_tries = 0;
    let mut cap_ptr = dev.pci_read8(PCI_CAPABILITY_POINTER_REGISTER);
    while cap_ptr != 0 && current_tries < PCI_CAPABILITY_LIST_MAX {
        let cap_id = dev.pci_read8(cap_ptr as u32);
        if cap_id == capability_id {
            return Some(cap_ptr);
        }

        cap_ptr = dev.pci_read8(cap_ptr as u32 + PCI_CAPABILITY_NEXT_POINTER_OFFSET);
        current_tries += 1;
    }

    None
}

fn xhci_configure_interrupts(dev: &PciDevice, max_interrupters: u32) -> Result<XhciInterruptConfig, PciDeviceInitError> {
    //msi-x mode uses two interrupters (commands and transfers)
    let msix_cap_ptr = find_pci_capability(dev, PCI_CAPABILITY_ID_MSIX).filter(|_| max_interrupters >= 2);

    if let Some(msix_cap_ptr) = msix_cap_ptr {
        match dev.configure_msix(msix_cap_ptr, 2) {
            Ok(config) => {
                return Ok(XhciInterruptConfig::Msix {
                    capability: config.capability,
                    pba: config.pba,
                    command_vector: config.vectors[0],
                    transfer_vector: config.vectors[1],
                });
            }
            Err(error) => {
                kprintln_xhci!(Warn, "MSI-X setup failed ({:?}), falling back to MSI.", error);
            }
        }
    }

    //msi-x was not found or failed so use msi instead
    let msi_cap_ptr = find_pci_capability(dev, PCI_CAPABILITY_ID_MSI).ok_or(XhciMsiCapabilityNotFound)?;
    let msi_config = dev.configure_msi(msi_cap_ptr, 1)?;
    Ok(
        XhciInterruptConfig::Msi {
            capability: msi_config.capability,
            vector: msi_config.vectors[0],
        }
    )
}


unsafe fn xhci_alloc_scratchpad(cap_base: VirtAddr, dcbaa: &mut DcbaaOwner) -> Result<ScratchpadArea, PciDeviceInitError> {
    let hcsparams2 = mmio_read::<u32>(cap_base, 0x08);
    let hi = (hcsparams2 >> 21) & 0x1F;
    let lo = (hcsparams2 >> 27) & 0x1F;
    let count = ((hi << 5) | lo) as usize;
    kprintln_xhci_debug!( "Scratchpad buffers required: {}", count);

    if count == 0 {
        return Ok(ScratchpadArea {
            _array: None,
            _buffers: Vec::new(),
        });
    }

    //on failure, buffers already allocated are freed by DmaAlloc's Drop
    let array = dma_alloc_zeroed(count * 8, 4096).ok_or(PciDeviceInitError::DmaAllocationFailure)?;
    let entries = array.as_slice_mut::<u64>(count);
    let mut buffers = Vec::with_capacity(count);

    for index in 0..count {
        let buffer = dma_alloc_zeroed(4096, 4096).ok_or(PciDeviceInitError::DmaAllocationFailure)?;
        ptr::write_volatile(&mut entries[index], buffer.phys.as_u64());
        buffers.push(buffer);
    }

    dcbaa.set_context(0, array.phys.as_u64()); // DCBAA[0] = scratchpad array

    Ok(ScratchpadArea {
        _array: Some(array),
        _buffers: buffers,
    })
}

/// Allocates an event ring plus its segment table and programs the interrupter registers.
unsafe fn xhci_setup_interrupter(
    operational_base: VirtAddr,
    runtime_base: VirtAddr,
    index: u8,
    kind: XhciInterrupterKind,
    name: &'static str,
) -> Result<Arc<XhciInterrupter>, PciDeviceInitError> {
    let offset = runtime_interrupter_offset(index);

    let (ring_dma, ring_trbs) =
        TrbRing::dma_alloc(EVENT_RING_TRBS).ok_or(PciDeviceInitError::DmaAllocationFailure)?;

    kprintln_xhci_debug!( "Allocated DMA for the {} event ring at phys{:#011x}; virt: {:#011x} with align {}",
        name, ring_dma.phys, ring_dma.virt, ring_dma.layout.align());

    let erst_dma = xhci_alloc_dma_erst(ring_dma.phys, EVENT_RING_TRBS as u32)
        .ok_or(PciDeviceInitError::DmaAllocationFailure)?;

    //created before the registers are programmed, so a failure leaves the interrupter untouched
    let ring = EventRing::new(ring_trbs, ring_dma.phys).ok_or(PciDeviceInitError::InitializationFailure)?;

    kprintln_xhci_debug!( "Allocated DMA for the {} erst at phys{:#011x}; virt: {:#011x} with align {}",
        name, erst_dma.phys, erst_dma.virt, erst_dma.layout.align());

    mmio_write::<u32>(
        runtime_base,
        RT_ERSTSZ as u64 + offset,
        SINGLE_ERST_SEGMENT,
    );
    mmio_write::<u64>(
        runtime_base,
        RT_ERSTBA as u64 + offset,
        erst_dma.phys.as_u64(),
    );
    mmio_write::<u64>(
        runtime_base,
        RT_ERDP as u64 + offset,
        ring_dma.phys.as_u64() & !ERDP_RESERVED_BITS,
    );

    let iman = mmio_read::<u32>(runtime_base, RT_IMAN as u64 + offset);
    mmio_write::<u32>(
        runtime_base,
        RT_IMAN as u64 + offset,
        iman | INTERRUPTER_MANAGEMENT_ENABLE,
    );

    Ok(Arc::new(XhciInterrupter::new(
        operational_base,
        runtime_base,
        offset,
        ring,
        ring_dma,
        erst_dma,
        kind,
        name,
    )))
}

#[derive(Clone, Copy, Debug)]
pub enum XhciInterrupterKind {
    Primary,
    Transfer,
}

enum XhciInterruptConfig {
    Msix {
        capability: MsixCapability,
        pba: MsixPBA,
        command_vector: InterruptVector,
        transfer_vector: InterruptVector,
    },
    Msi {
        capability: MsiCapability,
        vector: InterruptVector,
    },
}

unsafe impl Send for XhciInterruptConfig {}
unsafe impl Sync for XhciInterruptConfig {}

//==================================================================================================
//  REGISTERS
//==================================================================================================
pub struct XhciRegs {
    cap_base: VirtAddr,
    operational_base: VirtAddr,
    runtime_base: VirtAddr,
    doorbell_offset: u32,
    context_size: u32,
    max_slots: u32,
    max_ports: usize,
    supported_protocols: Vec<XhciPortInfo>,
}

impl XhciRegs {
    fn usb_status(&self) -> u32 {
        unsafe { mmio_read::<u32>(self.operational_base, OP_REG_USBSTS as u64) }
    }

    fn is_halted(&self) -> bool {
        self.usb_status() & XHCI_STATUS_HALTED != 0
    }

    fn has_host_system_error(&self) -> bool {
        self.usb_status() & XHCI_STATUS_HOST_SYSTEM_ERROR != 0
    }

    fn has_host_controller_error(&self) -> bool {
        self.usb_status() & XHCI_STATUS_HOST_CONTROLLER_ERROR != 0
    }

    fn has_save_restore_error(&self) -> bool {
        self.usb_status() & XHCI_STATUS_SAVE_RESTORE_ERROR != 0
    }

    fn has_any_error(&self) -> bool {
        self.usb_status()
            & (XHCI_STATUS_HOST_SYSTEM_ERROR | XHCI_STATUS_HOST_CONTROLLER_ERROR | XHCI_STATUS_SAVE_RESTORE_ERROR)
            != 0
    }

    fn is_valid_port(&self, port: u8) -> bool {
        port != 0 && (port as usize) <= self.max_ports
    }

    fn port_info(&self, port: u8) -> Option<XhciPortInfo> {
        if !self.is_valid_port(port) {
            return None;
        }

        self.supported_protocols.get((port - 1) as usize).copied()
    }

    fn portsc(&self, port: u8) -> PortStatusControl {
        PortStatusControl::from_port(self.operational_base, port)
    }

    fn portsc_ack_changes(&self, port: u8, snapshot: PortStatusControl) {
        PortStatusControl::ack_changes_of(snapshot).write_to_port(self.operational_base, port);
    }

    fn portsc_issue_reset(&self, port: u8) {
        let portsc = self.portsc(port);
        let mut cmd = PortStatusControl::write_from_raw(portsc.raw());
        cmd.pr_write();
        cmd.write_to_port(self.operational_base, port);
    }

    fn portsc_set_link_state(&self, port: u8, state: PortLinkState) {
        let portsc = self.portsc(port);
        let mut cmd = PortStatusControl::write_from_raw(portsc.raw());
        cmd.pls_write(state);
        cmd.write_to_port(self.operational_base, port);
    }

    #[inline(always)]
    fn ring_command_doorbell(&self) {
        unsafe {
            mmio_write::<u32>(self.cap_base, self.doorbell_offset as u64, 0);
        }
    }

    #[inline(always)]
    fn ring_doorbell(&self, slot_id: u8, endpoint_id: u8, stream_id: u16) {
        let doorbell_value = (endpoint_id as u32) | ((stream_id as u32) << 16);
        unsafe {
            mmio_write::<u32>(
                self.cap_base,
                (self.doorbell_offset + slot_id as u32 * 4) as u64,
                doorbell_value,
            );
        }
    }
}

//==================================================================================================
//  PORT STATE
//==================================================================================================
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum ResumePhase {
    Resume,
    RExit,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum SetConfigurationPhase {
    PendingEndpoint,
    PendingDma,
}

#[derive(Copy, Clone, Debug, PartialEq)]
enum PortState {
    Idle,
    Debounce { generation: usize },
    ResetInProgress { attempts: u8 },
    Enabled,
    Resuming { phase: ResumePhase },
}

#[derive(Copy, Clone, Debug, PartialEq)]
enum XhciDeviceConfigurationState {
    Unconfigured,
    PendingSetConfiguration,
    Configured,
    PendingHubConfiguration { is_super_speed: bool },
}

/// Per-port state machine plus the slot currently assigned to each port.
struct PortTable {
    state: [PortState; MAX_PORT_ENTRIES],
    slot: [Option<u8>; MAX_PORT_ENTRIES],
}

impl PortTable {
    fn new() -> Self {
        Self {
            state: [PortState::Idle; MAX_PORT_ENTRIES],
            slot: [None; MAX_PORT_ENTRIES],
        }
    }

    fn state(&self, port: u8) -> PortState {
        self.state[port as usize]
    }

    fn set_state(&mut self, port: u8, state: PortState) {
        self.state[port as usize] = state;
    }

    fn slot(&self, port: u8) -> Option<u8> {
        self.slot[port as usize]
    }

    fn set_slot(&mut self, port: u8, slot_id: u8) {
        self.slot[port as usize] = Some(slot_id);
    }

    fn clear_slot(&mut self, port: u8) {
        self.slot[port as usize] = None;
    }
}

//==================================================================================================
//  DCBAA / COMMAND RING / SCRATCHPAD OWNERSHIP
//==================================================================================================
struct DcbaaOwner {
    dma: DmaAlloc,
}

impl DcbaaOwner {
    fn new(dma: DmaAlloc) -> Self {
        Self { dma }
    }

    fn phys(&self) -> PhysAddr {
        self.dma.phys
    }

    fn table(&self) -> &Dcbaa {
        unsafe { self.dma.as_ref::<Dcbaa>() }
    }

    fn table_mut(&mut self) -> &mut Dcbaa {
        unsafe { &mut *self.dma.virt.as_mut_ptr::<Dcbaa>() }
    }

    fn set_context(&mut self, slot_id: usize, addr: u64) {
        self.table_mut().set_context(slot_id, addr)
    }

    fn clear_context(&mut self, slot_id: usize) {
        self.table_mut().clear_context(slot_id)
    }

    fn context_virt(&self, slot_id: usize) -> VirtAddr {
        self.table().get_context_virt(slot_id)
    }
}

//one lock because they're used together
struct CommandQueue {
    ring: CommandRing,
    shadow: ShadowRing<COMMAND_RING_TRBS>,
    dma: DmaAlloc,
}

impl CommandQueue {
    fn new(dma: DmaAlloc, ring: CommandRing) -> Self {
        let shadow = ShadowRing::new(dma.phys);
        Self { ring, shadow, dma }
    }

    fn submit(&mut self, trb: Trb, context: CommandContext) -> Result<PhysAddr, RingError> {
        let phys = self.ring.enqueue(trb)?;
        self.shadow.save_context_by_phys_addr(phys, context);
        Ok(phys)
    }

    fn take_context(&mut self, phys: PhysAddr) -> CommandContext {
        self.shadow.take_context_by_phys_addr(phys)
    }

    fn contains(&self, phys: PhysAddr) -> bool {
        let base = self.dma.phys.as_u64();
        let end = base + (COMMAND_RING_TRBS * size_of::<Trb>()) as u64;
        let addr = phys.as_u64();

        addr >= base && addr < end && (addr - base) % size_of::<Trb>() as u64 == 0
    }
}

unsafe impl Send for CommandQueue {}

/// Scratchpad buffers - for controller only
struct ScratchpadArea {
    _array: Option<DmaAlloc>,
    _buffers: Vec<DmaAlloc>,
}

//==================================================================================================
//  DEVICES
//==================================================================================================
#[derive(Ord, Eq, PartialEq, PartialOrd, Clone, Copy, Debug)]
struct TrbPhysAddr(u64);

impl Trb {
    /// The address must point at a TRB inside a ring owned by this controller.
    unsafe fn from_trb_phys_addr(address: TrbPhysAddr) -> Self {
        ptr::read_volatile(physical_to_virtual(PhysAddr::new(address.0)).as_ptr::<Trb>())
    }
}

struct TransferRingSlot {
    ring: TransferRing,
    _dma: DmaAlloc,
    halted_request: Option<Arc<IrqMutex<UsbTransferRequest>>>,
    halted_attempts: usize,
    halt_reason: XhciHaltReason,
    soft_retry_trb: Option<TrbPhysAddr>, //key of the request during soft reset
}

#[derive(Copy, Clone, Debug, PartialEq)]
enum XhciHaltReason {
    None = 0,
    Babble = 1,
    Stall = 2,
    TransactionError = 3,
    TransactionErrorExhausted = 4,
    SplitTransactionError = 5,
    UnknownError = 6,
}

/// Where a device sits in the USB topology
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XhciDeviceLocation {
    root_port: u8,
    route_string: u32,
    speed: u8,
    transaction_translator: Option<XhciTransactionTranslator>,
    parent_hub_slot_id: Option<u8>,
    port_on_parent: u8,
}

impl core::fmt::Display for XhciDeviceLocation {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.is_on_root_port() {
            write!(formatter, "PORT {}", self.root_port)
        } else {
            write!(formatter, "PORT {} ROUTE {:#x}", self.root_port, self.route_string)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XhciTransactionTranslator {
    hub_slot_id: u8,
    hub_port_number: u8,
    is_multi_tt: bool,
}

impl XhciDeviceLocation {
    const ROUTE_STRING_MAX_TIERS: u32 = 5;
    const ROUTE_STRING_MAX_PORT: u8 = 15;

    pub fn on_root_port(root_port: u8, speed: u8) -> Self {
        Self {
            root_port,
            route_string: 0,
            speed,
            transaction_translator: None,
            parent_hub_slot_id: None,
            port_on_parent: root_port,
        }
    }

    /// Location of a device on hub_port of the hub.
    /// Returns None past 5 hub tiers that route string can address
    pub fn behind_hub(&self, hub_slot_id: u8, hub_is_multi_tt: bool, hub_port: u8, speed: u8) -> Option<Self> {
        let depth = self.hub_depth();
        if depth >= Self::ROUTE_STRING_MAX_TIERS {
            return None;
        }

        let route_port = hub_port.min(Self::ROUTE_STRING_MAX_PORT) as u32;
        let route_string = self.route_string | (route_port << (4 * depth));

        //the first HS hub on the way down owns the TT deeper FS hubs reuse it
        let transaction_translator = if self.is_high_speed() && Self::is_low_or_full_speed_id(speed) {
            Some(XhciTransactionTranslator {
                hub_slot_id,
                hub_port_number: hub_port,
                is_multi_tt: hub_is_multi_tt,
            })
        } else {
            self.transaction_translator.filter(|_| Self::is_low_or_full_speed_id(speed))
        };

        Some(Self {
            root_port: self.root_port,
            route_string,
            speed,
            transaction_translator,
            parent_hub_slot_id: Some(hub_slot_id),
            port_on_parent: hub_port,
        })
    }

    pub fn root_port(&self) -> u8 { self.root_port }
    pub fn route_string(&self) -> u32 { self.route_string }
    pub fn speed(&self) -> u8 { self.speed }
    pub fn is_on_root_port(&self) -> bool { self.route_string == 0 }
    pub fn parent_hub_slot_id(&self) -> Option<u8> { self.parent_hub_slot_id }
    pub fn is_behind_transaction_translator(&self) -> bool { self.transaction_translator.is_some() }
    pub fn is_high_speed(&self) -> bool { self.speed == XhciPortSpeed::HIGH_SPEED }
    pub fn is_super_speed_or_higher(&self) -> bool { self.speed >= XhciPortSpeed::SUPER_SPEED }
    pub fn is_low_or_full_speed(&self) -> bool { Self::is_low_or_full_speed_id(self.speed) }

    pub fn hub_depth(&self) -> u32 {
        (0..Self::ROUTE_STRING_MAX_TIERS)
            .take_while(|tier| (self.route_string >> (4 * tier)) & 0xF != 0)
            .count() as u32
    }

    pub fn port_on_parent(&self) -> u8 {
        self.port_on_parent
    }

    pub fn default_max_packet_size_0(&self) -> u32 {
        match self.speed {
            XhciPortSpeed::HIGH_SPEED => 64,
            speed if speed >= XhciPortSpeed::SUPER_SPEED => 512,
            _ => 8,
        }
    }

    pub fn write_to_slot_context(&self, slot_context: &mut SlotContext) {
        slot_context.set_root_hub_port(self.root_port);
        slot_context.set_route_string(self.route_string);
        slot_context.set_speed(self.speed);

        let transaction_translator = self.transaction_translator.unwrap_or(XhciTransactionTranslator {
            hub_slot_id: 0,
            hub_port_number: 0,
            is_multi_tt: false,
        });
        slot_context.set_parent_hub_slot(transaction_translator.hub_slot_id);
        slot_context.set_parent_port(transaction_translator.hub_port_number);
        slot_context.set_multi_tt(transaction_translator.is_multi_tt);
    }

    fn is_low_or_full_speed_id(speed: u8) -> bool {
        speed == XhciPortSpeed::LOW_SPEED || speed == XhciPortSpeed::FULL_SPEED
    }
}

pub struct XhciDevice {
    input_context_dma: DmaAlloc,
    device_context_dma: DmaAlloc,
    transfer_rings: Vec<Option<TransferRingSlot>>,
    location: XhciDeviceLocation,
    slot_id: u8,
    first_8_bytes_of_device_descriptor: Option<DmaAlloc>,
    descriptor_probe_trb: Option<TrbPhysAddr>,
    pending_requests: BTreeMap<TrbPhysAddr, Arc<IrqMutex<UsbTransferRequest>>>,
    configuration_state: XhciDeviceConfigurationState,
    is_disconnecting: bool,
    /// Keyed by the Status Stage TRB
    ep0_residual_on_short_data_stage: Option<(TrbPhysAddr, usize)>,
}

unsafe impl Send for XhciDevice {}

impl XhciDevice {
    fn new(
        input_context_dma: DmaAlloc,
        ep0_transfer_ring_dma: DmaAlloc,
        ep0_transfer_ring: TransferRing,
        device_context_dma: DmaAlloc,
        location: XhciDeviceLocation,
        slot_id: u8,
    ) -> Self {
        let mut transfer_rings = Vec::with_capacity(MAX_DCI as usize + 1);
        transfer_rings.push(None); //dci=0 is slot context
        transfer_rings.push(Some(TransferRingSlot {
            ring: ep0_transfer_ring,
            _dma: ep0_transfer_ring_dma,
            halted_request: None,
            halted_attempts: 0,
            halt_reason: XhciHaltReason::None,
            soft_retry_trb: None,
        }));

        for i in 0..(MAX_DCI as usize + 1 - 2) {
            transfer_rings.push(None); //I just want to finish this...
        }

        XhciDevice {
            input_context_dma,
            device_context_dma,
            transfer_rings,
            location,
            slot_id,
            first_8_bytes_of_device_descriptor: None,
            descriptor_probe_trb: None,
            pending_requests: BTreeMap::new(),
            configuration_state: XhciDeviceConfigurationState::Unconfigured,
            is_disconnecting: false,
            ep0_residual_on_short_data_stage: None,
        }
    }

    /// Returns `false` if the device was already being disconnected.
    fn begin_disconnect(&mut self) -> bool {
        !core::mem::replace(&mut self.is_disconnecting, true)
    }

    /// Every request of the device, including the ones held in the middle of an endpoint reset.
    fn take_all_requests(&mut self) -> Vec<Arc<IrqMutex<UsbTransferRequest>>> {
        let halted_requests = self.transfer_rings
            .iter_mut()
            .flatten()
            .filter_map(|ring| ring.halted_request.take());

        let mut requests: Vec<_> = halted_requests.collect();
        requests.extend(core::mem::take(&mut self.pending_requests).into_values());
        requests
    }

    fn location(&self) -> XhciDeviceLocation {
        self.location
    }

    fn root_port(&self) -> u8 {
        self.location.root_port()
    }

    fn output_context(&self) -> &DeviceContext {
        unsafe { self.device_context_dma.as_ref::<DeviceContext>() }
    }

    fn output_context_mut(&mut self) -> &mut DeviceContext {
        unsafe { &mut *self.device_context_dma.virt.as_mut_ptr::<DeviceContext>() }
    }

    fn input_context(&self) -> &InputContext {
        unsafe { self.input_context_dma.as_ref::<InputContext>() }
    }

    fn input_context_mut(&mut self) -> &mut InputContext {
        unsafe { &mut *self.input_context_dma.virt.as_mut_ptr::<InputContext>() }
    }

    fn transfer_ring_mut(&mut self, dci: u8) -> Option<&mut TransferRing> {
        self.transfer_rings
            .get_mut(dci as usize)?
            .as_mut()
            .map(|slot| &mut slot.ring)
    }

    fn insert_pending(&mut self, trb: TrbPhysAddr, request: Arc<IrqMutex<UsbTransferRequest>>) {
        self.pending_requests.insert(trb, request);
    }

    fn take_pending(&mut self, trb: TrbPhysAddr) -> Option<Arc<IrqMutex<UsbTransferRequest>>> {
        self.pending_requests.remove(&trb)
    }

    /// Control transfers are keyed by their Status Stage TRB, but an error in the Data Stage
    /// reports the Data Stage TRB, the status stage is the next TRB on the ring
    unsafe fn take_pending_for_event(&mut self, dci: u8, event_trb: TrbPhysAddr) -> Option<Arc<IrqMutex<UsbTransferRequest>>> {
        if let Some(request) = self.take_pending(event_trb) {
            return Some(request);
        }

        if dci != EP0_DCI || event_trb.0 == 0 || Trb::from_trb_phys_addr(event_trb).trb_type() != Trb::TRB_DATA_STAGE {
            return None;
        }

        self.take_pending(status_stage_after(event_trb))
    }

    fn take_halted_request(&mut self, dci: u8) -> Option<Arc<IrqMutex<UsbTransferRequest>>> {
        let ring = self.transfer_rings.get_mut(dci as usize)?.as_mut()?;

        if ring.halted_request.is_none() {
            return None;
        }

        ring.halted_request.take()
    }

    /// Removes one outstanding request so the caller can fail it.
    fn pop_pending(&mut self) -> Option<Arc<IrqMutex<UsbTransferRequest>>> {
        self.pending_requests.pop_first().map(|(_, request)| request)
    }

    /// Removes the requests whose TRBs are on the transfer ring of `dci`. Requests waiting for
    /// a command (keyed by the command TRB) stay.
    fn take_ring_requests(&mut self, dci: u8) -> Vec<Arc<IrqMutex<UsbTransferRequest>>> {
        let Some(ring) = self.transfer_rings.get(dci as usize).and_then(|ring| ring.as_ref()) else {
            return Vec::new();
        };
        let first_trb = ring.ring.ring().trb_phys(0).as_u64();
        let last_trb = ring.ring.ring().trb_phys(TRANSFER_RING_TRBS - 1).as_u64();

        let keys: Vec<TrbPhysAddr> = self.pending_requests
            .keys()
            .filter(|trb| (first_trb..=last_trb).contains(&trb.0))
            .copied()
            .collect();

        keys.into_iter().filter_map(|trb| self.pending_requests.remove(&trb)).collect()
    }

    fn take_descriptor_probe(&mut self, trb: TrbPhysAddr) -> bool {
        if self.descriptor_probe_trb == Some(trb) {
            self.descriptor_probe_trb = None;
            return true;
        }

        false
    }

    /// The `bMaxPacketSize0` field the device reported, or `None` if the descriptor was never
    /// read back.
    fn reported_max_packet_size_0(&self) -> Option<u8> {
        let buffer = self.first_8_bytes_of_device_descriptor.as_ref()?;
        // Byte 7 of the device descriptor, the last one of the eight that were requested.
        unsafe { buffer.read_unaligned::<u8>(7) }
    }

    /// Queues a control transfer on EP0 and returns the address of the Status Stage TRB,
    /// which is the TRB the resulting transfer event points at.
    unsafe fn ep0_issue_request(
        &mut self,
        interrupter_target: u16,
        bm_request_type: u8,
        b_request: u8,
        transfer_length: usize,
        w_value: u16,
        w_index: u16,
        buffer_phys: Option<u64>,
    ) -> Result<TrbPhysAddr, RingError> {
        let has_data = transfer_length > 0;
        let is_in = (bm_request_type & 0x80) != 0;

        let data_buffer_phys = if has_data {
            match buffer_phys {
                Some(phys) => Some(phys),
                None => return Err(RingError::Unsupported),
            }
        } else {
            None
        };

        let transfer_ring = match self.transfer_ring_mut(EP0_DCI) {
            Some(ring) => ring,
            None => return Err(RingError::Unsupported),
        };

        let mut setup_stage_td = SetupStageTrb::new();
        let trt = if !has_data {
            SetupTransferType::NoDataStage
        } else if is_in {
            SetupTransferType::InDataStage
        } else {
            SetupTransferType::OutDataStage
        };

        setup_stage_td.set_trt(trt);
        setup_stage_td.set_transfer_length(8);
        setup_stage_td.set_ioc(false);
        setup_stage_td.set_idt(true);
        setup_stage_td.set_bm_request_type(bm_request_type);
        setup_stage_td.set_b_request(b_request);
        setup_stage_td.set_w_value(w_value); //low byte - descriptor index, high byte - descriptor type
        setup_stage_td.set_w_index(w_index);
        setup_stage_td.set_w_length(transfer_length as u16);
        setup_stage_td.set_interrupter_target(interrupter_target);

        transfer_ring.enqueue(*setup_stage_td.raw())?;

        if let Some(dma_alloc) = data_buffer_phys {
            let mut data_stage_td = DataStageTrb::new();
            let direction = if is_in { 1 } else { 0 };

            data_stage_td.set_direction(direction);
            data_stage_td.set_transfer_length(transfer_length as u32);
            data_stage_td.set_chain(false);
            data_stage_td.set_ioc(false);
            data_stage_td.set_isp(true); //report an event on short packet
            data_stage_td.set_idt(false);
            data_stage_td.set_data_buffer(dma_alloc);
            data_stage_td.set_interrupter_target(interrupter_target);

            transfer_ring.enqueue(*data_stage_td.raw())?;
        }

        let mut status_stage_td = StatusStageTrb::new();
        let status_direction = if has_data && is_in { 0 } else { 1 }; //reversed to the data stage

        status_stage_td.set_direction(status_direction);
        status_stage_td.set_chain(false);
        status_stage_td.set_ioc(true);
        status_stage_td.set_interrupter_target(interrupter_target);

        let status_phys = transfer_ring.enqueue(*status_stage_td.raw())?;

        Ok(TrbPhysAddr(status_phys.as_u64()))
    }

    unsafe fn issue_normal_transfer(
        &mut self,
        interrupter_target: u16,
        dci: u8,
        dma_buf: Option<u64>,
        transfer_length: usize,
    ) -> Result<TrbPhysAddr, RingError> {
        let transfer_ring = match self.transfer_ring_mut(dci) {
            Some(ring) => ring,
            None => return Err(RingError::Unsupported),
        };

        let buf_addr = dma_buf.unwrap_or(0);

        let mut normal_trb = NormalTrb::new();
        normal_trb.set_data_buffer(buf_addr);
        normal_trb.set_transfer_length(transfer_length as u32);
        normal_trb.set_interrupt_on_completion(true);
        normal_trb.set_interrupt_on_short_packet(true);
        normal_trb.set_chain(false);
        normal_trb.set_interrupter_target(interrupter_target);

        let phys = transfer_ring.enqueue(*normal_trb.raw())?;

        Ok(TrbPhysAddr(phys.as_u64()))
    }
}

//==================================================================================================
//  INTERRUPTER
//==================================================================================================
struct EventRingState {
    ring: EventRing,
    _ring_dma: DmaAlloc,
    _erst_dma: DmaAlloc,
}

unsafe impl Send for EventRingState {}

pub struct XhciInterrupter {
    controller: Once<Weak<XHCI>>, //prevents reference counting loop
    operational_base: VirtAddr,
    runtime_base: VirtAddr,
    interrupter_offset: u64,
    event_ring: IrqMutex<EventRingState>,
    kind: XhciInterrupterKind,
    name: &'static str,
}

impl XhciInterrupter {
    fn new(
        operational_base: VirtAddr,
        runtime_base: VirtAddr,
        interrupter_offset: u64,
        ring: EventRing,
        ring_dma: DmaAlloc,
        erst_dma: DmaAlloc,
        kind: XhciInterrupterKind,
        name: &'static str,
    ) -> Self {
        Self {
            controller: Once::new(),
            operational_base,
            runtime_base,
            interrupter_offset,
            event_ring: IrqMutex::new(EventRingState {
                ring,
                _ring_dma: ring_dma,
                _erst_dma: erst_dma,
            }),
            kind,
            name,
        }
    }

    fn set_controller(&self, xhci: &Arc<XHCI>) {
        self.controller.call_once(|| Arc::downgrade(xhci));
    }

    fn controller(&self) -> Option<Arc<XHCI>> {
        self.controller.get().and_then(Weak::upgrade)
    }

    /// Advances the Event Ring Dequeue Pointer and clears the Event Handler Busy flag.
    fn ack(&self, dequeue_phys: u64) {
        unsafe {
            mmio_write::<u64>(
                self.runtime_base,
                RT_ERDP as u64 + self.interrupter_offset,
                (dequeue_phys & ERDP_PTR_MASK) | ERDP_EHB,
            );
        }
    }

    /// Acknowledges IMAN.IP and USBSTS.EINT.
    fn acknowledge_interrupt(&self) {
        unsafe {
            let iman = mmio_read::<u32>(self.runtime_base, RT_IMAN as u64 + self.interrupter_offset);
            mmio_write::<u32>(
                self.runtime_base,
                RT_IMAN as u64 + self.interrupter_offset,
                iman | INTERRUPTER_MANAGEMENT_PENDING,
            );

            mmio_write::<u32>(
                self.operational_base,
                OP_REG_USBSTS as u64,
                XHCI_STATUS_EVENT_INTERRUPT,
            );
        }
    }

    /// Copies up to [`EVENT_BATCH_TRBS`] events out of the ring and advances ERDP.
    /// Event ring lock is released before events are dispatched, so a handler that
    /// needs the command ring or a device cant block the other interrupter's ring.
    fn drain_batch(&self, batch: &mut [Trb; EVENT_BATCH_TRBS]) -> usize {
        let mut count = 0;

        let dequeue_phys = {
            let mut state = self.event_ring.lock();
            let mut attempts = 0;

            while count < EVENT_BATCH_TRBS && attempts < EVENT_RING_TRBS {
                attempts += 1;

                match state.ring.dequeue() {
                    Ok(trb) => {
                        batch[count] = trb;
                        count += 1;
                    }
                    Err(RingError::Empty) => break,
                    Err(x) => {
                        kprintln_xhci!(Error, "Malformed TRB detected on Event Ring. RingError: {:?}", x);
                    }
                }
            }

            state.ring.get_dequeue_phys()
        };

        if let Ok(phys) = dequeue_phys {
            self.ack(phys.as_u64());
        }

        count
    }

    unsafe fn handle(&self) {
        self.acknowledge_interrupt();

        let Some(xhci) = self.controller() else {
            kprintln_xhci!(
                Warn,
                "{} interrupter fired with no controller present in software.",
                self.name
            );
            return;
        };

        let hce = xhci.regs.has_host_controller_error();
        let hse = xhci.regs.has_host_system_error();

        if hce {
            kprintln_xhci!(Error, "Host controller error detected!");
        }

        if hse {
            kprintln_xhci!(Error, "Host system error detected!");
        }

        if hce || hse {
            return;
        }

        let mut batch = [Trb::new(); EVENT_BATCH_TRBS];
        let max_drains: u8 = 5;
        let mut current_drains: u8 = 0;

        while current_drains < max_drains {
            let count = self.drain_batch(&mut batch);
            for trb in &batch[..count] {
                xhci.dispatch_event(*trb);
            }

            if count < EVENT_BATCH_TRBS {
                break;
            }

            current_drains += 1;
        }
    }
}

fn xhci_irq_handler(_: InterruptVector, _: InterruptStackFrame, context: usize) {
    if context == 0 {
        kprintln_xhci!(Warn, "IRQ without interrupter context.");
        unsafe {
            if let Some(lapic) = LAPIC.get() {
                lapic.eoi();
            }
        }
        return;
    }

    unsafe {
        let interrupter = &*(context as *const XhciInterrupter);
        interrupter.handle();

        if let Some(lapic) = LAPIC.get() {
            lapic.eoi();
        }
    }
}

//==================================================================================================
//  CONTROLLER
//==================================================================================================
pub struct XHCI {
    regs: XhciRegs,
    pci_device: PciDevice,
    dcbaa: IrqMutex<DcbaaOwner>,
    commands: IrqMutex<CommandQueue>,
    devices: IrqMutex<BTreeMap<u8, Arc<IrqMutex<XhciDevice>>>>,
    ports: IrqMutex<PortTable>,
    interrupters: Vec<Arc<XhciInterrupter>>,
    interrupt_config: XhciInterruptConfig,
    transfer_interrupter_target: u16,
    _scratchpad: ScratchpadArea,
    id: usize,
    /// Ports of hubs on this bus that are, or wait to be, between PORT_RESET and Address Device
    default_address: IrqMutex<UsbDefaultAddressSemaphore>,
}

impl XHCI {
    /// Gives back the default address held by a device that never got its address, and the one
    /// held by a port of the device if it is a hub.
    fn release_default_address_of_device(&self, location: XhciDeviceLocation, slot_id: u8) {
        if let Some(parent_hub_slot_id) = location.parent_hub_slot_id() {
            let next = self.default_address.lock().release(parent_hub_slot_id, location.port_on_parent() as u16);
            self.hand_default_address_to(next);
        }

        let next = self.default_address.lock().release_hub(slot_id);
        self.hand_default_address_to(next);
    }

    /// The next waiting port sends its PORT_RESET outside every controller lock.
    fn hand_default_address_to(&self, next: Option<(Arc<UsbDevice>, u16)>) {
        let Some((next_hub_device, next_port_number)) = next else {
            return;
        };

        self.start_default_address_timeout(next_hub_device.hardware_id, next_port_number);
        schedule_soon(move || {
            usb_hub_send_port_reset(next_hub_device, next_port_number);
        });
    }

    fn start_default_address_timeout(&self, hub_hardware_id: u8, hub_port: u16) {
        let Some(acquired_at_ms) = self.default_address.lock().owner_acquired_at_ms(hub_hardware_id, hub_port) else {
            return;
        };

        defer_with_xhci(self.id, DEFAULT_ADDRESS_TIMEOUT_MS, move |xhci| {
            //the port may have released and acquired it again since, that ownership has its own timeout
            let owner_acquired_at_ms = xhci.default_address.lock().owner_acquired_at_ms(hub_hardware_id, hub_port);
            if owner_acquired_at_ms != Some(acquired_at_ms) {
                return;
            }

            kprintln_xhci!(
                Warn,
                "[SLOT {}] Hub port {} held the default address for {} ms, releasing it.",
                hub_hardware_id,
                hub_port,
                DEFAULT_ADDRESS_TIMEOUT_MS
            );
            xhci.release_default_address(hub_hardware_id, hub_port);
        });
    }

    fn send_command(&self, trb: Trb, context: CommandContext) -> Result<PhysAddr, RingError> {
        let phys = {
            let mut commands_guard = self.commands.lock();
            commands_guard.submit(trb, context)?
        };
        compiler_fence(Ordering::SeqCst);

        unsafe { _mm_mfence() }
        self.regs.ring_command_doorbell();

        self.start_command_timeout(phys);
        Ok(phys)
    }

    fn start_command_timeout(&self, command_trb_phys: PhysAddr) {
        defer_with_xhci(self.id, COMMAND_TIMEOUT_MS, move |xhci| {
            let dequeue_phys = xhci.commands.lock().ring.ring().get_dequeue_phys();
            if dequeue_phys != command_trb_phys {
                return;
            }

            kprintln_xhci!(Warn, "Command at {:#x} did not complete in {} ms, aborting it.", command_trb_phys.as_u64(), COMMAND_TIMEOUT_MS);
            //while the ring runs, only the stop and abort bits of CRCR are used
            unsafe { mmio_write::<u64>(xhci.regs.operational_base, OP_REG_CRCR as u64, COMMAND_RING_ABORT) };
        });
    }

    fn start_control_transfer_timeout(&self, slot_id: u8, request_trb: TrbPhysAddr) {
        defer_with_xhci(self.id, CONTROL_TRANSFER_TIMEOUT_MS, move |xhci| {
            let Some(device) = xhci.device_from_slot_id(slot_id) else {
                return;
            };

            //the max packet size probe has no request, a device that does not answer it is dropped
            let is_descriptor_probe = device.lock().take_descriptor_probe(request_trb);
            if is_descriptor_probe {
                kprintln_xhci!(Warn, "[SLOT {}] Device did not answer the max packet size probe in {} ms, disabling it.", slot_id, CONTROL_TRANSFER_TIMEOUT_MS);
                let location = device.lock().location();
                unsafe { xhci.disable_device_slot(location, slot_id) };
                return;
            }

            {
                let mut dev = device.lock();
                if !dev.pending_requests.contains_key(&request_trb) {
                    return;
                }

                let Some(ring) = dev.transfer_rings[EP0_DCI as usize].as_mut() else {
                    return;
                };
                //a halt being handled right now owns the endpoint, its own path finishes the request
                if ring.halted_request.is_some() || ring.halt_reason != XhciHaltReason::None {
                    return;
                }

                //a timed out SET_CONFIGURATION or hub descriptor never reaches the completion that
                //moves the state on, so a later control transfer would be routed by the stale state
                dev.configuration_state = match dev.configuration_state {
                    PendingSetConfiguration => XhciDeviceConfigurationState::Unconfigured,
                    PendingHubConfiguration { .. } => Configured,
                    configuration_state => configuration_state,
                };

                let request = dev.take_pending(request_trb);
                let Some(ring) = dev.transfer_rings[EP0_DCI as usize].as_mut() else {
                    return;
                };
                ring.halted_request = request;
                ring.halt_reason = XhciHaltReason::UnknownError;
            }

            kprintln_xhci!(Warn, "[SLOT {}] Control transfer did not complete in {} ms, stopping EP0.", slot_id, CONTROL_TRANSFER_TIMEOUT_MS);
            if let Err(error) = xhci.cancel_request_for_device(slot_id, EP0_DCI) {
                kprintln_xhci!(Error, "[SLOT {}] Sending Stop Endpoint for the timed out control transfer failed: {:?}.", slot_id, error);
                let _ = xhci.take_halted_request_and_submit_error(slot_id, EP0_DCI);
            }
        });
    }

    fn device_from_slot_id(&self, slot_id: u8) -> Option<Arc<IrqMutex<XhciDevice>>> {
        self.devices.lock().get(&slot_id).cloned()
    }

    /// Requests slot teardown for `port`. Expects the caller to already hold the port table.
    unsafe fn disable_slot_locked(&self, ports: &mut PortTable, port: u8) {
        let Some(slot_id) = ports.slot(port) else {
            kprintln_xhci!(
                Warn,
                "[PORT {}] Tried detaching device with no slot assigned (or not present in software)!",
                port
            );
            ports.set_state(port, PortState::Idle);
            return;
        };

        //the device may not exist yet if Address Device was never sent
        let location = self
            .device_from_slot_id(slot_id)
            .map(|device| device.lock().location())
            .unwrap_or(XhciDeviceLocation::on_root_port(port, XhciPortSpeed::UNKNOWN));

        self.send_disable_slot_command(location, slot_id);
        ports.set_state(port, PortState::Idle);
    }

    unsafe fn disable_slot(&self, port: u8) {
        let mut ports = self.ports.lock();
        self.disable_slot_locked(&mut ports, port);
    }

    unsafe fn disable_device_slot(&self, location: XhciDeviceLocation, slot_id: u8) {
        //should cover every falure path, so that no device locks the bus
        self.release_default_address_of_device(location, slot_id);

        if location.is_on_root_port() {
            self.disable_slot(location.root_port());
        } else {
            self.send_disable_slot_command(location, slot_id);
        }
    }

    fn send_disable_slot_command(&self, location: XhciDeviceLocation, slot_id: u8) {
        let disable_slot_trb = DisableSlotCommandTrb::new(slot_id);
        if let Err(error) = self.send_command(
            *disable_slot_trb.raw(),
            CommandContext::DisableSlot { location, slot_id },
        ) {
            kprintln_xhci!(
                Error,
                "[SLOT {}] [{}] Sending disable slot command failed: {:?}.",
                slot_id,
                location,
                error
            );
        }
    }

    unsafe fn resume_port(&self, ports: &mut PortTable, port: u8) {
        self.regs.portsc_set_link_state(port, PortLinkState::Resume);
        kprintln_xhci_debug!( "[PORT {}] Transitioning port to Resume state.", port);
        ports.set_state(
            port,
            PortState::Resuming {
                phase: ResumePhase::Resume,
            },
        );
        schedule_resume_to_rexit(self, port);
    }

    /// Continues the reset state machine after a Port Reset Change event.
    unsafe fn complete_port_reset(
        &self,
        ports: &mut PortTable,
        port: u8,
        portsc: PortStatusControl,
    ) {
        if !portsc.ccs_read() {
            kprintln_xhci_debug!(
                "[PORT {}] Device was disconnected before reset could be completed.",
                port
            );
            ports.set_state(port, PortState::Idle);
            return;
        }

        if portsc.ped_read() && !portsc.pr_read() && portsc.pls_read() == U0 {
            kprintln_xhci_debug!( "[PORT {}] Successfully reset port.", port);
            ports.set_state(port, PortState::Enabled);
        } else {
            if let PortState::ResetInProgress { attempts } = ports.state(port) {
                if attempts < PORT_RESET_MAX_ATTEMPTS && portsc.ccs_read() {
                    kprintln_xhci!(
                        Warn,
                        "[PORT {}] Port reset was incomplete, retry {}.",
                        port,
                        attempts + 1
                    );
                    ports.set_state(
                        port,
                        PortState::ResetInProgress {
                            attempts: attempts + 1,
                        },
                    );
                    schedule_reset_timeout(self, port, attempts + 1);
                    self.regs.portsc_issue_reset(port);
                    return;
                }
            }

            kprintln_xhci!(
                Warn,
                "[PORT {}] Port reset timed out, PORTSC={:#010x} (PED={} PLS={:?} PRC={} CCS={}.)",
                port,
                portsc.raw(),
                portsc.ped_read(),
                portsc.pls_read(),
                portsc.prc_read(),
                portsc.ccs_read()
            );
            ports.set_state(port, PortState::Idle);
            return;
        }

        //we did reset the slot, so now we're in enabled state
        kprintln_xhci_debug!( "[PORT {}] Sending enable slot command for port.", port);

        self.issue_enable_slot_command(port, ports);
    }

    fn issue_enable_slot_command(&self, port: u8, ports: &mut PortTable) {
        let location = XhciDeviceLocation::on_root_port(port, self.regs.portsc(port).ps_read());
        if self.send_enable_slot_command(location).is_err() {
            ports.set_state(port, PortState::Idle);
        }
    }

    fn send_enable_slot_command(&self, location: XhciDeviceLocation) -> Result<(), RingError> {
        let slot_type = 0; //99,9999999999% cases its just zero
        let trb = EnableSlotCommandTrb::new_command(slot_type);
        self.send_command(*trb.raw(), CommandContext::EnableSlot { location })
            .map(|_| ())
            .inspect_err(|error| {
                kprintln_xhci!(
                    Error,
                    "[{}] Sending enable slot command failed: {:?}.",
                    location,
                    error
                );
            })
    }


    unsafe fn dispatch_event(self: &Arc<Self>, trb: Trb) {
        let trb_type = trb.trb_type();

        if trb_type == Trb::TRB_PORT_STATUS_CHANGE_EVENT {
            match trb.try_as_port_status_change_event() {
                Ok(event) => self.on_port_status_change(event),
                Err(error) => {
                    kprintln_xhci!(Error, "Cannot parse port status change TRB: {:?}.", error);
                }
            }
        } else if trb_type == Trb::TRB_COMMAND_COMPLETION_EVENT {
            match trb.try_as_command_completion_event() {
                Ok(event) => self.on_command_completion(event),
                Err(error) => {
                    kprintln_xhci!(Error, "Cannot parse command completion TRB: {:?}.", error);
                }
            }
        } else if trb_type == Trb::TRB_TRANSFER_EVENT {
            match trb.try_as_transfer_event() {
                Ok(event) => self.on_transfer_event(event),
                Err(error) => {
                    kprintln_xhci!(Error, "Cannot parse transfer event TRB: {:?}.", error);
                }
            }
        } else if trb_type == Trb::TRB_HOST_CONTROLLER_EVENT {
            match trb.try_as_host_controller_event() {
                Ok(event) => self.on_host_controller_event(event),
                Err(error) => {
                    kprintln_xhci!(Error, "Cannot parse host controller event TRB: {:?}.", error);
                }
            }
        } else {
            kprintln_xhci!(Warn, "Unhandled TRB type {} received.", trb_type);
        }
    }

    unsafe fn on_host_controller_event(self: &Arc<Self>, trb: HostControllerEventTrb) {
        match trb.completion_code() {
            TrbCompletionCode::EVENT_RING_FULL_ERROR => {
                kprintln_xhci!(Warn, "Event ring is full - events are handled to slowly.");
            },
            code => {
                kprintln_xhci!(Error, "Host controller event with completion code {}.", code);
            },
        }
    }

    unsafe fn on_port_status_change(self: &Arc<Self>, trb: PortStatusChangeEventTrb) {
        let port = trb.port_id();

        if !self.regs.is_valid_port(port) {
            kprintln_xhci!(
                Warn,
                "[INVALID PORT {}] Ignoring port status change for this invalid port.",
                port
            );
            return;
        }

        let portsc = self.regs.portsc(port);
        let mut ports = self.ports.lock();

        kprintln_xhci_debug!(
            "[PORT {}] PSC event for port: PORTSC={:#010x} [CSC={} PEC={} PRC={} PLC={} WRC={} OCC={}] CCS={} PED={} PLS={:?} state={:?}",
            port, portsc.raw(),
            portsc.csc_read(), portsc.pec_read(), portsc.prc_read(),
            portsc.plc_read(), portsc.wrc_read(), portsc.occ_read(),
            portsc.ccs_read(), portsc.ped_read(), portsc.pls_read(),
            ports.state(port)
        );

        self.regs.portsc_ack_changes(port, portsc);
        kprintln_xhci_debug!( "[PORT {}] Cleared port status change event.", port);

        let speed = portsc.ps_read();
        let is_usb3 = speed == XhciPortSpeed::SUPER_SPEED || speed == XhciPortSpeed::SUPER_SPEED_PLUS;
        if is_usb3 && portsc.prc_read() {
            kprintln_xhci_debug!( "[PORT {}] USB3 device performed hardware reset successfully.", port);
            self.issue_enable_slot_command(port, &mut *ports);
            return;
        }


        let mut reset_completed = false;
        if portsc.prc_read() {
            if matches!(ports.state(port), PortState::ResetInProgress { .. }) {
                self.complete_port_reset(&mut ports, port, portsc);
                reset_completed = true;
            } else {
                kprintln_xhci!(
                    Warn,
                    "[PORT {}] Unexpected PRC in state {:?}.",
                    port,
                    ports.state(port)
                );
            }
        }

        if !portsc.csc_read() {
            return;
        }

        let protocol = self
            .regs
            .port_info(port)
            .map(|info| info.protocol)
            .unwrap_or(XhciPortProtocol::Unknown);

        if !portsc.ccs_read() {
            self.hadle_device_detach_locked(port, protocol, ports);
            return;
        }

        if reset_completed || matches!( ports.state(port),
                PortState::Debounce { .. } | PortState::ResetInProgress { .. }
            ) {
            kprintln_xhci_debug!(
                "[PORT {}] Connect status change belongs to the connection already being enumerated.",
                port
            );
            return;
        }

        if ports.slot(port).is_some() {
            kprintln_xhci!(
                Warn,
                "[PORT {}] Device on addressed port disconnected/bounced (state {:?}).",
                port,
                ports.state(port)
            );

            self.disable_slot_locked(&mut ports, port);
        }

        ports.set_state(port, PortState::Debounce { generation: 0 });
        schedule_debounce(self, port, 0);

        kprintln_xhci!(
            Info,
            "[PORT {}] Attach detected with {} protocol.",
            port,
            protocol
        );
    }

    /// Called with PortsTable mutex locked
    unsafe fn hadle_device_detach_locked(&self, port: u8, protocol: XhciPortProtocol, mut ports: IrqGuard<PortTable>) {
        kprintln_xhci!(
                Info,
                "[PORT {}] Detach detected with {} protocol.",
                port,
                protocol
            );

        let Some(slot_id) = ports.slot[port as usize] else {
            kprintln_xhci_debug!("No slot_id for port {} was found on detach.", port);
            return;
        };

        let Some(device) = self.device_from_slot_id(slot_id) else {
            kprintln_xhci!(Error, "No device found for slot {} on detach.", slot_id);
            self.disable_slot_locked(&mut ports, port);
            return;
        };

        if !device.lock().begin_disconnect() {
            kprintln_xhci_debug!("[SLOT {}] Detach of a device that is already being disconnected.", slot_id);
            return;
        }

        complete_all_requests_disconnected(&device);
        //a hub on the root port may hold the default address for one of its ports
        self.release_default_address_of_device(device.lock().location(), slot_id);
        self.disable_slot_locked(&mut ports, port);
    }

    fn disconnect_device_by_slot(&self, slot_id: u8) -> Result<(), &'static str> {
        let device = self.device_from_slot_id(slot_id).ok_or("No device with this slot.")?;

        let location = {
            let mut device = device.lock();
            if !device.begin_disconnect() {
                return Err("Device is already being disconnected.");
            }
            device.location()
        };

        kprintln_xhci!(Info, "[SLOT {}] [{}] Disconnecting device.", slot_id, location);

        complete_all_requests_disconnected(&device);
        unsafe { self.disable_device_slot(location, slot_id) };
        Ok(())
    }

    unsafe fn on_endpoint_configured(self: &Arc<Self>, trb: CommandCompletionEventTrb) {
        let phys_addr = TrbPhysAddr(trb.command_trb_pointer());
        let (configuration_state, req) = {
            let Some(dev_lock) = self.device_from_slot_id(trb.slot_id()) else {
                kprintln_xhci!(Error, "[SLOT {}] Configure endpoint completed for a device not present in software.", trb.slot_id());
                return;
            };
            let mut dev = dev_lock.lock();

            //we already inserted the request to the map with the key of command trb
            let Some(req) = dev.pending_requests.remove(&phys_addr) else {
                kprintln_xhci!(Error, "[SLOT {}] No pending request present for configure endpoint event.", trb.slot_id());
                return;
            };

            let configuration_state = dev.configuration_state;
            if trb.completion_code() != TrbCompletionCode::SUCCESS {
                //otherwise next SET_CONFIGURATION would be mistaken for a retry
                dev.configuration_state = XhciDeviceConfigurationState::Unconfigured;
            } else if matches!(configuration_state, PendingHubConfiguration { .. }) {
                dev.configuration_state = Configured;
            }

            (configuration_state, req)
        };

        if trb.completion_code() != TrbCompletionCode::SUCCESS {
            kprintln_xhci!(Error, "[SLOT {}] Configure endpoint command failed with code {}.", trb.slot_id(), trb.completion_code());
            complete_request(req, UsbTransferStatus::Error, 0);
            return;
        }

        if let PendingHubConfiguration { .. } = configuration_state {
            kprintln_xhci_debug!( "[SLOT {}] Hub fields of the slot context configured.", trb.slot_id());
            complete_request(req, UsbTransferStatus::Completed, 0);
            return;
        }

        if !matches!(configuration_state, PendingSetConfiguration) {
            kprintln_xhci!(Warn, "Tried sending SET_CONFIGURATION while not in pending set configuration state.");
            return;
        }

        defer_with_xhci(self.id, 0, move |xhci1| {
            let xhci = xhci1.clone();

            kprintln_xhci_debug!( "Endpoint configured, sending SET_CONFIGURATION request.");
            let Some(dev_lock) = xhci.device_from_slot_id(trb.slot_id()) else {
                kprintln_xhci!(Error, "[SLOT {}] Device disappeared before SET_CONFIGURATION.", trb.slot_id());
                complete_request(req, UsbTransferStatus::Error, 0);
                return;
            };

            let Some(setup) = req.lock().setup_packet else {
                kprintln_xhci!(Error, "[SLOT {}] No setup packet in set configuration request.", trb.slot_id());
                complete_request(req, UsbTransferStatus::Error, 0);
                return;
            };

            let mut dev = dev_lock.lock();
            let issued = dev.ep0_issue_request(
                xhci.transfer_interrupter_target,
                setup.bm_request_type,
                setup.b_request,
                0,
                setup.w_value,
                setup.w_index,
                None, //you stupid idiot there's no dma buffer inside set configuration
            );

            let Ok(phys_address_new) = issued else {
                drop(dev);
                kprintln_xhci!(Error, "[SLOT {}] Failed to issue set configuration request after configure endpoint command.", trb.slot_id());
                complete_request(req, UsbTransferStatus::Error, 0);
                return;
            };

            kprintln_xhci_debug!( "Issued ep0 set configuration request.");

            //this allocates memory, so it could've cause deadlocks if called from IRQ context
            dev.pending_requests.insert(
                phys_address_new,
                req
            );

            xhci.regs.ring_doorbell(dev.slot_id, 1,0);
        });
    }

    unsafe fn on_command_completion(self: &Arc<Self>, trb: CommandCompletionEventTrb) {
        let command_trb_phys = PhysAddr::new(trb.command_trb_pointer());

        if trb.completion_code() == TrbCompletionCode::COMMAND_RING_STOPPED {
            kprintln_xhci_debug!("Command ring stopped at {:#x}, restarting it.", command_trb_phys.as_u64());
            self.regs.ring_command_doorbell();
            return;
        }

        let context = {
            let mut commands = self.commands.lock();
            if !commands.contains(command_trb_phys) {
                kprintln_xhci!(
                    Error,
                    "Command completion points at {:#x}, which is outside the command ring.",
                    command_trb_phys.as_u64()
                );
                return;
            }
            commands.take_context(command_trb_phys)
        };

        let command_trb = ptr::read_volatile(physical_to_virtual(command_trb_phys).as_ptr::<Trb>());

        {
            let mut ring = self.commands.lock();
            ring.ring.advance_dequeue_index(true);
        }

        if !command_trb.is_command_trb() {
            kprintln_xhci!(
                Error,
                "Command completion points at a non-command TRB (type {}) at {:#x}.",
                command_trb.trb_type(),
                command_trb_phys.as_u64()
            );
            return;
        }

        match command_trb.trb_type() {
            Trb::TRB_ENABLE_SLOT_COMMAND => self.on_enable_slot_completion(trb, context),
            Trb::TRB_ADDRESS_DEVICE_COMMAND => {
                self.on_address_device_completion(trb, context, command_trb)
            }
            Trb::TRB_DISABLE_SLOT_COMMAND => self.on_disable_slot_completion(trb, context),
            Trb::TRB_EVALUATE_CONTEXT_COMMAND => self.on_evaluate_context_completion(trb),
            Trb::TRB_CONFIGURE_ENDPOINT_COMMAND => self.on_endpoint_configured(trb),
            Trb::TRB_RESET_ENDPOINT_COMMAND => self.on_endpoint_reset_completion(trb, command_trb),
            Trb::TRB_SET_DEQUEUE_PTR_COMMAND => self.on_set_dequeue_ptr_completion(trb, command_trb),
            Trb::TRB_STOP_ENDPOINT_COMMAND => self.on_stop_endpoint_completion(trb, command_trb),
            other => {
                kprintln_xhci!(
                    Warn,
                    "[SLOT {}] Received unhandled command completion event with type {}.",
                    trb.slot_id(),
                    other
                );
            }
        }
    }

    unsafe fn on_enable_slot_completion(
        self: &Arc<Self>,
        trb: CommandCompletionEventTrb,
        context: CommandContext,
    ) {
        let slot_id = trb.slot_id();
        let CommandContext::EnableSlot { location } = context else {
            kprintln_xhci!(
                Error,
                "[SLOT {}] Invalid command context type! Expected enable slot, found {:?}.",
                slot_id,
                context
            );
            return;
        };
        let port = location.root_port();

        //devices behind a hub have no port table entry, the slot itself is the key
        if !location.is_on_root_port() {
            if trb.completion_code() != TrbCompletionCode::SUCCESS || slot_id == 0 {
                kprintln_xhci!(
                    Warn,
                    "[SLOT {}][{}] Handling enable slot command resulted in non successful exit code {}.",
                    slot_id, location, trb.completion_code()
                );
                if slot_id != 0 {
                    self.send_disable_slot_command(location, slot_id);
                }
                self.release_default_address_of_device(location, slot_id);
                return;
            }

            defer_with_xhci(self.id, 0, move |xhci| unsafe {
                xhci.allocate_device(location, slot_id)
            });
            return;
        }

        {
            let mut ports = self.ports.lock();

            if trb.completion_code() != TrbCompletionCode::SUCCESS || slot_id == 0 {
                kprintln_xhci!(
                    Warn,
                    "[SLOT {}][PORT {}] Handling enable slot command resulted in non successful exit code {}.",
                    slot_id, port, trb.completion_code()
                );
                self.disable_slot_locked(&mut ports, port);
                return;
            }

            //check if the port has a slot bound to it already to prevent weird stuff
            if let Some(existing) = ports.slot(port) {
                kprintln_xhci!(
                    Warn,
                    "[SLOT {}][PORT {}] Port already owns slot {}, giving the duplicate slot back.",
                    slot_id,
                    port,
                    existing
                );

                self.send_disable_slot_command(location, slot_id);
                return;
            }

            kprintln_xhci_debug!(
                "[PORT {}] Successfully assigned slot {}.",
                port,
                slot_id
            );
            ports.set_slot(port, slot_id);
        }

        defer_with_xhci(self.id, 0, move |xhci| unsafe {
            xhci.allocate_device(location, slot_id)
        });
    }

    /// Builds the input context, EP0 transfer ring and output device context for a freshly
    /// enabled slot, then issues Address Device.
    unsafe fn allocate_device(self: &Arc<Self>, location: XhciDeviceLocation, slot_id: u8) {
        let port = location.root_port();

        if location.is_on_root_port() {
            let ports = self.ports.lock();
            if ports.slot(port) != Some(slot_id) {
                kprintln_xhci!(
                    Error,
                    "[SLOT {}][PORT {}] Aborting allocation - port state changed.",
                    slot_id,
                    port
                );
                return;
            }
        }

        kprintln_xhci_debug!(
            "[SLOT {}][{}] Began allocating data structures for device.",
            slot_id,
            location
        );

        let Some(input_context_dma) = dma_alloc_zeroed(size_of::<InputContext>(), 4096) else {
            kprintln_xhci!(
                Error,
                "[SLOT {}][PORT {}] Failed to allocate input context.",
                slot_id,
                port
            );
            self.disable_device_slot(location, slot_id);
            return;
        };

        let Some((transfer_ring_dma, transfer_trbs)) = TrbRing::dma_alloc(TRANSFER_RING_TRBS) else {
            kprintln_xhci!(
                Error,
                "[SLOT {}][PORT {}] Failed to allocate transfer ring for device.",
                slot_id,
                port
            );
            self.disable_device_slot(location, slot_id);
            return;
        };

        let Some(device_context_dma) = dma_alloc_zeroed(size_of::<DeviceContext>(), 4096) else {
            kprintln_xhci!(
                Error,
                "[SLOT {}][PORT {}] Failed to allocate device context for device.",
                slot_id,
                port
            );
            self.disable_device_slot(location, slot_id);
            return;
        };

        let input_context = input_context_dma.as_mut::<InputContext>();
        let ic_control = input_context.control();
        ic_control.add_context(0);
        ic_control.add_context(1);

        let input_slot_context = input_context.slot::<SlotContext>(self.regs.context_size);
        location.write_to_slot_context(input_slot_context);
        input_slot_context.set_context_entries(1);

        let max_packet_size = location.default_max_packet_size_0();

        let Some(transfer_ring) = TransferRing::new(transfer_trbs, transfer_ring_dma.phys) else {
            kprintln_xhci!(
                Error,
                "[SLOT {}][PORT {}] Failed to create EP0 transfer ring for device.",
                slot_id,
                port
            );
            self.disable_device_slot(location, slot_id);
            return;
        };

        //ici=2 is the index of ep0
        let ep_0 = input_context.endpoint::<EndpointContext>(2, self.regs.context_size);
        ep_0.set_ep_type(EndpointContext::EP_TYPE_CONTROL);
        ep_0.set_max_packet_size(max_packet_size);
        ep_0.set_max_burst(0);
        ep_0.set_tr_dequeue_ptr(transfer_ring_dma.phys.as_u64());
        ep_0.set_dequeue_cycle_state(true);
        ep_0.set_interval(0);
        ep_0.set_max_pstreams(0);
        ep_0.set_mult(0);
        ep_0.set_error_count(3);

        let mut address_command_trb = AddressDeviceCommandTrb::new();
        address_command_trb.set_slot_id(slot_id);
        address_command_trb.set_input_context_pointer(input_context_dma.phys.as_u64());
        address_command_trb.set_bsr(false);

        let device_context_phys = device_context_dma.phys.as_u64();
        let device = XhciDevice::new(
            input_context_dma,
            transfer_ring_dma,
            transfer_ring,
            device_context_dma,
            location,
            slot_id,
        );

        self.devices
            .lock()
            .insert(slot_id, Arc::new(IrqMutex::new(device)));
        self.dcbaa
            .lock()
            .set_context(slot_id as usize, device_context_phys);

        kprintln_xhci_debug!(
            "[SLOT {}][PORT {}] Successfully allocated required data structures for device.",
            slot_id,
            port
        );

        if let Err(error) = self.send_command(
            *address_command_trb.raw(),
            CommandContext::AddressDevice { slot_id },
        ) {
            kprintln_xhci!(
                Error,
                "[SLOT {}][PORT {}] Failed to send address device command: {:?}.",
                slot_id,
                port,
                error
            );
            self.disable_device_slot(location, slot_id);
        }
    }

    unsafe fn on_address_device_completion(
        self: &Arc<Self>,
        trb: CommandCompletionEventTrb,
        context: CommandContext,
        command_trb: Trb,
    ) {
        let CommandContext::AddressDevice { slot_id } = context else {
            kprintln_xhci!(
                Error,
                "Invalid command context type! Expected AddressDevice found {:?}.",
                context
            );
            return;
        };

        if slot_id == 0 {
            kprintln_xhci!(Error, "[SLOT 0] 0 is not a valid slot ID inside command context!");
            return;
        }

        let Some(device) = self.device_from_slot_id(slot_id) else {
            kprintln_xhci!(
                Error,
                "[SLOT {}] Tried handling address device completion when device is not present in software!",
                slot_id
            );
            return;
        };

        let location = device.lock().location();
        let port = location.root_port();

        match trb.completion_code() {
            TrbCompletionCode::SUCCESS => {}
            TrbCompletionCode::CONTEXT_STATE_ERROR => {
                kprintln_xhci!(Error, "[SLOT {}] [PORT {}] Not in enabled state!", slot_id, port);
                return;
            }
            TrbCompletionCode::USB_TRANSACTION_ERROR => {
                kprintln_xhci_debug!(
                    "[SLOT {}] [PORT {}] SET_ADDRESS request was not successful. The device was likely removed.",
                    slot_id, port
                );
                self.disable_device_slot(location, slot_id);
                return;
            }
            TrbCompletionCode::SLOT_NOT_ENABLED_ERROR => {
                kprintln_xhci_debug!(
                    "[SLOT {}] [PORT {}] Was not enabled by enable slot command. The device was likely removed.",
                    slot_id, port
                );
                return;
            }
            code => {
                kprintln_xhci!(
                    Error,
                    "[SLOT {}] [PORT {}] Address Device Command FAILED with code: {}.",
                    slot_id,
                    port,
                    code
                );
                self.disable_device_slot(location, slot_id);
                return;
            }
        }

        let bsr = match AddressDeviceCommandTrb::from_raw(command_trb) {
            Ok(command) => command.bsr(),
            Err(error) => {
                kprintln_xhci!(
                    Error,
                    "[SLOT {}] Cannot parse the completed address device command: {:?}.",
                    slot_id,
                    error
                );
                return;
            }
        };

        if !self.verify_addressed_device(slot_id, bsr) {
            self.disable_device_slot(location, slot_id);
            return;
        }

        kprintln_xhci_debug!(
            "[SLOT {}] Successfully handled address device command.",
            slot_id
        );

        //now, we need to obtain the max packet size. for all the speeds except for full speed
        //this is already known and set before
        let Some(device_descriptor_8b) = dma_alloc_zeroed(8, 8) else {
            kprintln_xhci!(
                Error,
                "[SLOT {}] Failed to allocate memory for 8bytes of usb descriptor.",
                slot_id
            );
            return;
        };

        let transfer_length = 8;
        let w_index = 0;
        let interrupter_target = self.transfer_interrupter_target;

        let issued = {
            let mut dev = device.lock();
            let issued = dev.ep0_issue_request(
                interrupter_target,
                UsbBmRequestType::new(
                    UsbBmRequestType::DIR_DEVICE_TO_HOST,
                    UsbBmRequestType::TYPE_STANDARD,
                    UsbBmRequestType::REC_DEVICE,
                ),
                UsbBRequest::GET_DESCRIPTOR,
                transfer_length,
                WValue::new(WValue::DESC_DEVICE, 0),
                w_index,
                Some(device_descriptor_8b.phys.as_u64()),
            );

            if let Ok(status_stage_trb) = issued {
                dev.first_8_bytes_of_device_descriptor = Some(device_descriptor_8b);
                dev.descriptor_probe_trb = Some(status_stage_trb);
            }

            issued
        };

        match issued {
            Ok(status_stage_trb) => {
                self.regs.ring_doorbell(slot_id, EP0_DCI, 0);
                self.start_control_transfer_timeout(slot_id, status_stage_trb);
            }
            Err(error) => {
                kprintln_xhci!(
                    Error,
                    "[SLOT {}] Failed to request the device descriptor: {:?}.",
                    slot_id,
                    error
                );
            }
        }
    }

    /// Compares the slot context the controller produced against what was asked for.
    unsafe fn verify_addressed_device(&self, slot_id: u8, bsr: bool) -> bool {
        let output_context_virt = self.dcbaa.lock().context_virt(slot_id as usize);
        let output_device_context = &*(output_context_virt.as_ptr::<DeviceContext>());
        let output_slot_context = output_device_context.slot();
        let output_ep0 = output_device_context.endpoint(1, self.regs.context_size);

        let ep0_state = output_ep0.get_ep_state();
        if ep0_state != EndpointState::RUNNING {
            kprintln_xhci!(
                Error,
                "[SLOT {}] EP0 is in state {:?} after Address Device, expected RUNNING.",
                slot_id,
                ep0_state
            );
            return false;
        }

        let slot_state = output_slot_context.get_slot_state();
        let usb_address = output_slot_context.get_usb_address();

        if bsr {
            if slot_state != SlotState::DEFAULT || usb_address != 0 {
                kprintln_xhci!(
                    Error,
                    "[SLOT {}] Expected DEFAULT state with address 0 after BSR Address Device, got {:?}/{}.",
                    slot_id, slot_state, usb_address
                );
                return false;
            }
            return true;
        }

        if slot_state != SlotState::ADDRESSED || usb_address == 0 {
            kprintln_xhci!(
                Error,
                "[SLOT {}] Expected ADDRESSED state with a non-zero address, got {:?}/{}.",
                slot_id,
                slot_state,
                usb_address
            );
            return false;
        }

        kprintln_xhci_debug!(
            "[SLOT {}] SET_ADDRESS request completed successfully.",
            slot_id
        );
        true
    }

    unsafe fn on_disable_slot_completion(
        &self,
        trb: CommandCompletionEventTrb,
        context: CommandContext,
    ) {
        let CommandContext::DisableSlot {
            location,
            slot_id,
        } = context
        else {
            kprintln_xhci!(
                Error,
                "Invalid command context type! Expected SlotDisable found {:?}.",
                context
            );
            return;
        };

        if trb.completion_code() == TrbCompletionCode::SLOT_NOT_ENABLED_ERROR {
            kprintln_xhci!(
                Warn,
                "[SLOT {}] [{}] Disabling slot failed! Slot has not been enabled by an Enable Slot command.",
                slot_id, location
            );
        } else if trb.completion_code() != TrbCompletionCode::SUCCESS {
            kprintln_xhci!(
                Error,
                "[SLOT {}] [{}]  Disabling slot failed! Unexpected trb completion code {}.",
                slot_id,
                location,
                trb.completion_code()
            );
            return;
        }

        kprintln_xhci_debug!(
            "[SLOT {}] [{}]  Received successful Disable Slot command trb completion code.",
            slot_id,
            location
        );

        self.release_slot(location, slot_id);

        kprintln_xhci_debug!(
            "[SLOT {}] [{}]  Finished deallocating slot's memory.",
            slot_id,
            location
        );
    }

    fn take_halted_request_and_submit_error(&self, slot_id: u8, dci: u8) -> Result<(), ()> {
        let Some(dev) = self.device_from_slot_id(slot_id) else {
            kprintln_xhci!(Error, "No device with slot={} exists to take halted request from.", slot_id);
            return Err(());
        };

        let req = {
            let mut dev = dev.lock();
            match dev.take_halted_request(dci) {
                Some(req) => Some(req),
                //failed soft retry - its request never left pending_requests
                None => {
                    let soft_retry_trb = dev.transfer_rings[dci as usize]
                        .as_mut()
                        .and_then(|ring| ring.soft_retry_trb.take());

                    soft_retry_trb.and_then(|trb| unsafe { dev.take_pending_for_event(dci, trb) })
                }
            }
        };

        let Some(req) = req else {
            kprintln_xhci_debug!( "No halted request exists for device slot={}, dci={}.", slot_id, dci);
            return Err(());
        };

        complete_request(req, UsbTransferStatus::Error, 0);
        Ok(())
    }

    /// Drops all state belonging to a slot the controller has finished disabling.
    fn release_slot(&self, location: XhciDeviceLocation, slot_id: u8) {
        self.dcbaa.lock().clear_context(slot_id as usize);

        //devices behind a hub never had a port table entry
        if location.is_on_root_port() {
            let port = location.root_port();
            // Only reset the port when it is really this slot that is going away. A duplicate
            // slot handed back to the controller must not disturb the slot the port still uses.
            let mut ports = self.ports.lock();
            if ports.slot(port) == Some(slot_id) {
                ports.clear_slot(port);
                if !matches!(ports.state(port), PortState::Debounce { .. } | PortState::ResetInProgress { .. }) {
                    ports.set_state(port, PortState::Idle);
                }
            }
        }

        let device = self.devices.lock().remove(&slot_id);
        let Some(device) = device else {
            return;
        };

        //every device goes through here, also the ones without a driver
        if let Some(xhci) = xhci_by_id(self.id) {
            let controller: Weak<dyn UsbHostController> = Arc::downgrade(&xhci) as _;
            usb_unregister_device_by_hardware_id(&controller, slot_id);
        }

        // Requests are failed before `device` goes out of scope, because dropping it frees the
        // transfer rings and DMA buffers those requests refer to.
        loop {
            let pending = device.lock().pop_pending();
            let Some(request) = pending else {
                break;
            };

            complete_request(request, UsbTransferStatus::Error, 0);
        }
    }

    fn set_new_tr_dequeue_pointer(&self, address: PhysAddr, slot_id: u8, dci: u8, dequeue_cycle_state: bool) {
        let mut trb = SetTrDequeuePointerCommandTrb::new();

        trb.set_new_tr_dequeue_pointer(address.as_u64());
        trb.set_slot_id(slot_id);
        trb.set_endpoint_id(dci);
        trb.set_stream_id(0); //thats for bulk USB3 transfers only, so i dont care about that for now
        trb.set_dequeue_cycle_state(dequeue_cycle_state);

        kprintln_xhci_debug!( "[DCI={}] Setting TR dequeue pointer for EP to {:#011x}", dci, address.as_u64());
        if let Err(error) = self.send_command(
            *trb.raw(),
            CommandContext::Empty
        ) {
            kprintln_xhci!(Error, "[DCI={}] Failed to issue SET_TR_DEQUEUE_POINTER command for endpoint.", dci);
            let _ = self.take_halted_request_and_submit_error(slot_id, dci);
        }
    }

    fn on_stop_endpoint_completion(&self, command_completion_trb: CommandCompletionEventTrb, command_trb: Trb) {
        let command = match StopEndpointCommandTrb::from_raw(command_trb) {
            Ok(command) => command,
            Err(error) => {
                kprintln_xhci!(Error, "StopEndpoint parse error: {:?}", error);
                return;
            }
        };
        let slot_id = command.slot_id();
        let dci = command.endpoint_id();

        //CONTEXT_STATE_ERROR: the endpoint already stopped or halted on its own, it is still moved
        let code = command_completion_trb.completion_code();
        if code != TrbCompletionCode::SUCCESS && code != TrbCompletionCode::CONTEXT_STATE_ERROR {
            kprintln_xhci!(Error, "[SLOT {}] [DCI={}] Stop Endpoint failed with completion code {}.", slot_id, dci, code);
            let _ = self.take_halted_request_and_submit_error(slot_id, dci);
            return;
        }

        //moving to the enqueue pointer skips every TD queued on EP0, so their requests are failed
        //now, otherwise their own timeouts would move the dequeue pointer over newer requests
        let mut skipped_requests = Vec::new();
        let dequeue_target = self.device_from_slot_id(slot_id).and_then(|device| {
            let mut dev = device.lock();
            if dci == EP0_DCI {
                skipped_requests = dev.take_ring_requests(EP0_DCI);
            }
            let ring = dev.transfer_rings.get_mut(dci as usize)?.as_mut()?;
            ring.ring.get_enqueue_phys().ok().map(|address| (address, ring.ring.cycle_state()))
        });

        for request in skipped_requests {
            complete_request(request, UsbTransferStatus::Error, 0);
        }

        match dequeue_target {
            Some((new_address, dequeue_cycle_state)) => {
                self.set_new_tr_dequeue_pointer(new_address, slot_id, dci, dequeue_cycle_state);
            }
            None => {
                let _ = self.take_halted_request_and_submit_error(slot_id, dci);
            }
        }
    }

    fn on_set_dequeue_ptr_completion(&self, command_completion_trb: CommandCompletionEventTrb, command_trb: Trb) {
        let command = match SetTrDequeuePointerCommandTrb::from_raw(command_trb) {
            Ok(cmd) => cmd,
            Err(err) => {
                kprintln_xhci!(Error, "SetTrDequeuePointer parse error: {:?}", err);
                return;
            }
        };

        let code = command_completion_trb.completion_code();
        let dci = command.endpoint_id();
        let slot_id = command.slot_id();

        match code {
            TrbCompletionCode::TRB_ERROR => {
                kprintln_xhci!(Error, "[DCI={}] Invalid MaxPStreams value (> 0) - TRB_ERROR.", dci);
            },
            TrbCompletionCode::CONTEXT_STATE_ERROR => {
                kprintln_xhci!(Error, "[DCI={}] EP state != Stopped or Error or slot={} not configured - CONTEXT_STATE_ERROR.", dci, slot_id);
            },
            TrbCompletionCode::SLOT_NOT_ENABLED_ERROR => {
                kprintln_xhci!(Error, "[DCI={}] Slot {} not was not enabled.", dci, slot_id);
            },
            TrbCompletionCode::SUCCESS => {},
            _ => {
                kprintln_xhci!(Error, "[DCI={}] Unhandled error in set_dequeue_ptr command.", dci);
            }
        }

        if code != TrbCompletionCode::SUCCESS {
            if let Some(dev_lock) = self.device_from_slot_id(slot_id) {
                if let Some(ring) = dev_lock.lock().transfer_rings[dci as usize].as_mut() {
                    ring.halt_reason = XhciHaltReason::None;
                }
            }

            let _ = self.take_halted_request_and_submit_error(slot_id, dci);
            return;
        }

        kprintln_xhci_debug!( "Completed SET_DEQUEUE_PTR command for EP with DCI={}", dci);

        //requests submitted during the halt are on the ring without a doorbell, an empty ring
        //makes this a no-op for the controller
        self.regs.ring_doorbell(slot_id, dci, 0);

        let (request, is_within_attempts) = {
            let dev_lock = match self.device_from_slot_id(slot_id) {
                None => {
                    kprintln_xhci!(Error, "No device present at slot {}.", slot_id);
                    return;
                },
                Some(x) => x
            };
            let mut dev = dev_lock.lock();

            let Some(ring) = dev.transfer_rings.get_mut(dci as usize).and_then(|ring| ring.as_mut()) else {
                kprintln_xhci!(Error, "[SLOT {}] No transfer ring at DCI={} for SET_DEQUEUE_PTR completion.", slot_id, dci);
                return;
            };

            if matches!(
                ring.halt_reason,
                XhciHaltReason::Stall |
                XhciHaltReason::TransactionErrorExhausted |
                XhciHaltReason::SplitTransactionError |
                XhciHaltReason::UnknownError
            ) {
                kprintln_xhci_debug!( "Skipping retrying the request - halt reason was {:?}.", ring.halt_reason);
                let status = if ring.halt_reason == XhciHaltReason::Stall {
                    UsbTransferStatus::Stalled
                } else {
                    UsbTransferStatus::Error
                };
                ring.halt_reason = XhciHaltReason::None;
                let Some(req) = dev.take_halted_request(dci) else {
                    return;
                };

                complete_request(req, status, 0);
                return;
            }

            ring.halted_attempts += 1;

            let within_attempts = ring.halted_attempts <= MAX_EP_HALT_ATTEMPTS;

            if !within_attempts {
                ring.halted_attempts = 0; //this nonsense to lock the device once for no reason at all
            }

            (dev.take_halted_request(dci), within_attempts)
        };

        let Some(request) = request else {
            return;
        };

        //the request has been failing for too many times, so just error it
        if !is_within_attempts {
            complete_request(request, UsbTransferStatus::Error, 0);
            return;
        }

        if let Err(error) = self.submit_request(request) {
            kprintln_xhci!(Error, "[DCI={}] Submitting halted request failed: \"{}\".", dci, error);
        }
    }

    fn reset_endpoint(&self, slot_id: u8, endpoint_dci: u8, transfer_state_preserve: bool) {
        let mut reset_endpoint_trb = ResetEndpointCommandTrb::new();
        reset_endpoint_trb.set_endpoint_id(endpoint_dci);
        reset_endpoint_trb.set_slot_id(slot_id);
        reset_endpoint_trb.set_tsp(transfer_state_preserve);

        kprintln_xhci_debug!( "[SLOT{}] Resetting endpoint with dci={}.", slot_id, endpoint_dci);
        if let Err(error) = self.send_command(
            *reset_endpoint_trb.raw(),
            CommandContext::Empty
        ) {
           kprintln_xhci!(Error, "[SLOT{}] Failed to send reset endpoint command with dci={}.", slot_id, endpoint_dci);
            let _ = self.take_halted_request_and_submit_error(slot_id, endpoint_dci);
        }
    }

    fn on_endpoint_reset_completion(&self, command_completion_trb: CommandCompletionEventTrb, command_trb: Trb) {
        let Ok(command) = ResetEndpointCommandTrb::from_raw(command_trb) else {
            kprintln_xhci!(Info, "Failed to parse reset endpoint TRB.");
            return;
        };
        let slot_id = command_completion_trb.slot_id();
        let endpoint_dci = command.endpoint_id();

        let (slot_state, ep_state, halt_reason) = {
            let Some(dev_lock) = self.device_from_slot_id(slot_id) else {
                kprintln_xhci!(Info, "No device present at slot - on_endpoint_reset.");
                return;
            };
            let dev = dev_lock.lock();

            let Some(ring) = dev.transfer_rings.get(endpoint_dci as usize).and_then(|ring| ring.as_ref()) else {
                kprintln_xhci!(Error, "[SLOT {}] No transfer ring at DCI={} for reset endpoint completion.", slot_id, endpoint_dci);
                return;
            };
            let halt_reason = ring.halt_reason;

            let device_context = dev.output_context();
            let slot_context = device_context.slot();
            let ep_state = device_context.endpoint(endpoint_dci as usize, self.regs.context_size).get_ep_state();

            (slot_context.get_slot_state(), ep_state, halt_reason)
        };

        if slot_state == SlotState::DISABLED {
            kprintln_xhci!(Error, "[SLOT {}] Tried executing reset endpoint command on invalid slot state={}.", slot_id, slot_state);
            let _ = self.take_halted_request_and_submit_error(slot_id, endpoint_dci);
            return;
        }

        if command_completion_trb.completion_code() == TrbCompletionCode::CONTEXT_STATE_ERROR {
            if ep_state != EndpointState::HALTED {
                kprintln_xhci!(Error, "[SLOT {}] Tried executing reset endpoint command on endpoint not in halted state (state={}).", slot_id, slot_state);
            }
            let _ = self.take_halted_request_and_submit_error(slot_id, endpoint_dci);
            return;
        }

        if command_completion_trb.completion_code() != TrbCompletionCode::SUCCESS {
            kprintln_xhci!(Error, "[SLOT {}] Endpoint reset command failed with status {}", slot_id, command_completion_trb.completion_code());
            let _ = self.take_halted_request_and_submit_error(slot_id, endpoint_dci);
            return;
        }

        //if the error is transaction error, we perform a soft reset,
        //without setting tr dequeue pointer
        if halt_reason == XhciHaltReason::TransactionError {
            self.regs.ring_doorbell(slot_id, endpoint_dci, 0);
            return;
        }

        //the next step is sending a set tr dequeue pointer, to skip past the trb that points to
        //the broken transfer
        let (new_addr, dequeue_cycle_state, skipped_requests) = {
            let Some(dev_lock) = self.device_from_slot_id(slot_id) else {
                kprintln_xhci!(Error, "[SLOT {}] No device present at slot - on_endpoint_reset.", slot_id);
                return;
            };
            let mut dev = dev_lock.lock();
            let Some(ring) = dev.transfer_rings.get(endpoint_dci as usize).and_then(|ring| ring.as_ref()) else {
                kprintln_xhci!(Error, "[SLOT {}] No transfer ring at DCI={} to skip the broken TD on.", slot_id, endpoint_dci);
                return;
            };

            let Ok(new_addr) = ring.ring.get_enqueue_phys() else {
                kprintln_xhci!(Error, "[SLOT {}] Cannot read enqueue pointer of DCI={}.", slot_id, endpoint_dci);
                return;
            };
            let dequeue_cycle_state = ring.ring.cycle_state();

            //moving to the enqueue pointer skips every TD queued behind the broken one
            (new_addr, dequeue_cycle_state, dev.take_ring_requests(endpoint_dci))
        };

        for request in skipped_requests {
            complete_request(request, UsbTransferStatus::Error, 0);
        }

        self.set_new_tr_dequeue_pointer(new_addr, slot_id, endpoint_dci, dequeue_cycle_state)
    }

    unsafe fn on_evaluate_context_completion(self: &Arc<Self>, trb: CommandCompletionEventTrb) {
        let slot_id = trb.slot_id();

        if trb.completion_code() != TrbCompletionCode::SUCCESS {
            kprintln_xhci!(
                Error,
                "[SLOT {}] Evaluate context command completed with completion code {}.",
                slot_id,
                trb.completion_code()
            );
            return;
        }


        self.register_with_usb_core(slot_id);
    }

    unsafe fn on_transfer_event(self: &Arc<Self>, trb: TransferEventTrb) {
        let slot_id = trb.slot_id();
        let event_trb = TrbPhysAddr(trb.trb_pointer());
        let completion_code = trb.completion_code();
        let endpoint_dci = trb.endpoint_id();

        let Some(device) = self.device_from_slot_id(slot_id) else {
            kprintln_xhci!(
                Warn,
                "[SLOT {}] Transfer event for a device not present in software.",
                slot_id
            );
            return;
        };

        let status = match completion_code {
            TrbCompletionCode::SUCCESS | TrbCompletionCode::SHORT_PACKET => {
                UsbTransferStatus::Completed
            },
            TrbCompletionCode::USB_TRANSACTION_ERROR => {
                let soft_reset_requested = true;
                self.reset_halted_endpoint(&device, slot_id, endpoint_dci, event_trb, completion_code, soft_reset_requested);
                return;
            },
            TrbCompletionCode::BABBLE_DETECTED_ERROR |
            TrbCompletionCode::STALL_ERROR |
            TrbCompletionCode::SPLIT_TRANSACTION_ERROR => {
                let soft_reset_requested = false;
                self.reset_halted_endpoint(&device, slot_id, endpoint_dci, event_trb, completion_code, soft_reset_requested);
                return;
            }

            TrbCompletionCode::STOPPED |
            TrbCompletionCode::STOPPED_LENGTH_INVALID |
            TrbCompletionCode::STOPPED_SHORT_PACKET => {
                kprintln_xhci_debug!("[SLOT {}] [DCI={}] Endpoint stopped at {:#x}.", slot_id, endpoint_dci, event_trb.0);
                return;
            }

            code => {
                kprintln_xhci!(
                    Error,
                    "[SLOT {}] Transfer failed with completion code {}.",
                    slot_id,
                    code
                );

                //error path without a dedicated code
                //just check the endpoint state and determine if soft or hard reset it
                let endpoint_state = {
                    let dev = device.lock();
                    dev.output_context().endpoint(endpoint_dci as usize, self.regs.context_size).get_ep_state()
                };

                if endpoint_state == EndpointState::HALTED {
                    let soft_reset_requested = false;
                    self.reset_halted_endpoint(&device, slot_id, endpoint_dci, event_trb, code, soft_reset_requested);
                    return;
                }

                //ERROR state means TRB_ERROR, which is an invalid trb constructed by the software
                if endpoint_state == EndpointState::ERROR {
                    let failed_trb = Trb::from_trb_phys_addr(event_trb);
                    kprintln_xhci!(
                        Error,
                        "[SLOT {}] [DCI={}] Endpoint entered the Error state - malformed TRB. \
                        completion code={}, TRB at {:#011x}: type={} parameter={:#018x} status={:#010x} control={:#010x}, residual={}.",
                        slot_id,
                        endpoint_dci,
                        code,
                        event_trb.0,
                        failed_trb.trb_type(),
                        failed_trb.parameter(),
                        failed_trb.status(),
                        failed_trb.control(),
                        trb.transfer_length()
                    );

                    let (dequeue_target, skipped_requests) = {
                        let mut dev = device.lock();
                        let request = dev.take_pending_for_event(endpoint_dci, event_trb);
                        //moving to the enqueue pointer skips every TD queued behind the broken one
                        let skipped_requests = dev.take_ring_requests(endpoint_dci);

                        let dequeue_target = match dev.transfer_rings[endpoint_dci as usize].as_mut() {
                            Some(ring) => {
                                ring.halted_request = request;
                                ring.halt_reason = XhciHaltReason::UnknownError;
                                ring.ring.get_enqueue_phys().ok().map(|address| (address, ring.ring.cycle_state()))
                            }
                            None => None,
                        };

                        (dequeue_target, skipped_requests)
                    };

                    for request in skipped_requests {
                        complete_request(request, UsbTransferStatus::Error, 0);
                    }

                    //just move past it
                    if let Some((new_addr, dequeue_cycle_state)) = dequeue_target {
                        self.set_new_tr_dequeue_pointer(new_addr, slot_id, endpoint_dci, dequeue_cycle_state);
                    }
                    return;
                }

                UsbTransferStatus::Error
            }
        };

        //this reports number of bytes that were NOT TRANSFERRED
        let residual = trb.transfer_length() as usize;

        match self.finished_trb_type(event_trb) {
            Trb::TRB_DATA_STAGE => {
                //only a short packet reports the data stage
                device.lock().ep0_residual_on_short_data_stage = Some((status_stage_after(event_trb), residual));
            }
            Trb::TRB_STATUS_STAGE => {
                //saved residual counts if it belongs to this TD
                let short_data_stage = device.lock().ep0_residual_on_short_data_stage.take();
                let data_stage_residual = match short_data_stage {
                    Some((status_trb, data_residual)) if status_trb == event_trb => data_residual,
                    _ => 0,
                };

                self.on_control_transfer_completion(&device, slot_id, event_trb, status, residual + data_stage_residual)
            }
            Trb::TRB_NORMAL => {
                self.on_data_transfer_completion(&device, slot_id, event_trb, status, residual, endpoint_dci)
            }
            other => {
                kprintln_xhci_debug!(
                    "[SLOT {}] Transfer event for unhandled TRB type {} with completion code {}.",
                    slot_id,
                    other,
                    completion_code
                );
            }
        }
    }

    fn reset_halted_endpoint(
        &self,
        device: &Arc<IrqMutex<XhciDevice>>,
        slot_id: u8,
        dci: u8,
        event_trb: TrbPhysAddr,
        completion_code: u8,
        soft_reset_requested: bool,
    ) {
        //soft retry isnt allowed behind a HS hub TT and isoch endpoints
        let soft_reset_requested = soft_reset_requested && {
            let dev = device.lock();
            let device_context = dev.output_context();
            let slot_context = device_context.slot();
            let ep_type = device_context.endpoint(dci as usize, self.regs.context_size).get_ep_type();

            let is_behind_tt = slot_context.get_parent_hub_slot() != 0;
            let is_isoch = ep_type == EndpointContext::EP_TYPE_ISOCH_IN
                || ep_type == EndpointContext::EP_TYPE_ISOCH_OUT;

            if is_behind_tt || is_isoch {
                kprintln_xhci_debug!(
                    "[SLOT {}] [DCI={}] Soft retry not allowed (behind TT={}, isoch={}), doing a hard reset.",
                    slot_id, dci, is_behind_tt, is_isoch
                );
            }

            !is_behind_tt && !is_isoch
        };

        let is_soft_reset = {
            let mut dev = device.lock();

            let (is_soft_reset, halt_reason) = {
                let Some(endpoint) = dev.transfer_rings[dci as usize].as_mut() else {
                    kprintln_xhci!(Error, "No endpoint found at DCI={}.", dci);
                    return;
                };

                let is_soft_reset = if soft_reset_requested {
                    endpoint.halted_attempts += 1;
                    endpoint.halted_attempts <= MAX_EP_HALT_ATTEMPTS
                } else {
                    false
                };

                if soft_reset_requested && !is_soft_reset {
                    kprintln_xhci!(Error,
                        "Failed to soft reset the endpoint dci={} after {} tries.",
                        dci,
                        MAX_EP_HALT_ATTEMPTS
                    );
                    endpoint.halted_attempts = 0;
                }

                let halt_reason = match completion_code {
                    TrbCompletionCode::USB_TRANSACTION_ERROR if is_soft_reset => XhciHaltReason::TransactionError,
                    TrbCompletionCode::USB_TRANSACTION_ERROR => XhciHaltReason::TransactionErrorExhausted,
                    TrbCompletionCode::BABBLE_DETECTED_ERROR => XhciHaltReason::Babble,
                    TrbCompletionCode::STALL_ERROR => XhciHaltReason::Stall,
                    TrbCompletionCode::SPLIT_TRANSACTION_ERROR => XhciHaltReason::SplitTransactionError,
                    _ => {
                        kprintln_xhci!(Error, "Unhandled error type.");
                        XhciHaltReason::UnknownError
                    }
                };

                (is_soft_reset, halt_reason)
            };

            let halted_request = if is_soft_reset {
                None
            } else {
                let request = unsafe { dev.take_pending_for_event(dci, event_trb) };
                match request {
                    None => { kprintln_xhci_debug!( "Transfer TRB didn't point to a request at DCI={}.", dci); }
                    Some(_) => { kprintln_xhci_debug!( "Took pending request from endpoint DCI={} and halted it.", dci); }
                }
                request
            };

            if let Some(endpoint) = dev.transfer_rings[dci as usize].as_mut() {
                endpoint.halt_reason = halt_reason;
                if is_soft_reset {
                    endpoint.soft_retry_trb = Some(event_trb);
                } else {
                    endpoint.halted_request = halted_request;
                    endpoint.soft_retry_trb = None;
                }
            }

            is_soft_reset
        };

        self.reset_endpoint(slot_id, dci, is_soft_reset);
    }

    /// Type of the TRB a transfer event points at.
    /// Returns [`Trb::TRB_RESERVED0`] if there's no reported pointer.
    unsafe fn finished_trb_type(&self, event_trb: TrbPhysAddr) -> u8 {
        if event_trb.0 == 0 {
            return Trb::TRB_RESERVED0;
        }

        Trb::from_trb_phys_addr(event_trb).trb_type()
    }

    unsafe fn on_pending_set_configuration(&self, pending: Arc<IrqMutex<UsbTransferRequest>>, xhci_device: &Arc<IrqMutex<XhciDevice>>) {
        kprintln_xhci_debug!( "Began endpoint configuration for device.");

        let target_dev = {
            let req = pending.lock();
            req.target_device.clone()
        };

        let Some(configuration_tree) = target_dev.configuration_tree.get() else {
            kprintln_xhci!(Error, "Device has no interfaces present inside configuration descriptor.");
            return;
        };

        let context_size = self.regs.context_size;

        let mut dev = xhci_device.lock();
        let input_context = dev.input_context_dma.as_mut::<InputContext>();

        input_context.control().reset_flags();

        let output_slot_context = dev.output_context().slot();
        let input_slot_context = input_context.slot::<SlotContext>(context_size);


        input_slot_context.dword0 = output_slot_context.dword0;
        input_slot_context.dword1 = output_slot_context.dword1;
        input_slot_context.dword2 = output_slot_context.dword2;
        input_slot_context.dword3 = output_slot_context.dword3;

        let slot_context = input_context.slot::<SlotContext>(context_size);
        let mut max_dci = slot_context.get_context_entries();
        let mut configured_dcis: Vec<u8> = Vec::new();

        for interface in &configuration_tree.interfaces {
            for ep in &interface.endpoints {
                let transfer_ring_allocation = TrbRing::dma_alloc(TRANSFER_RING_TRBS)
                    .and_then(|(dma, trbs)| TransferRing::new(trbs, dma.phys).map(|ring| (dma, ring)));

                let Some((transfer_ring_dma, transfer_ring)) = transfer_ring_allocation else {
                    kprintln_xhci!(
                        Error,
                        "[SLOT {}] Failed to allocate transfer ring for endpoint {:#x}, rolling back configuration.",
                        dev.slot_id,
                        ep.b_endpoint_address
                    );

                    for dci in configured_dcis {
                        dev.transfer_rings[dci as usize] = None;
                    }
                    dev.configuration_state = XhciDeviceConfigurationState::Unconfigured;
                    drop(dev);
                    complete_request(pending, UsbTransferStatus::Error, 0);
                    return;
                };

                let dci = xhci_endpoint_address_to_dci(ep.b_endpoint_address);
                let ici = dci + 1;

                if dci > max_dci {
                    max_dci = dci;
                }

                input_context.control().add_context(dci);

                let ctx = input_context.endpoint::<EndpointContext>(ici as usize, context_size);
                ctx.set_tr_dequeue_ptr(transfer_ring_dma.phys.as_u64());
                ctx.set_dequeue_cycle_state(true);

                let max_packet_size = (ep.w_max_packet_size & 0x7FF) as u32;
                ctx.set_max_packet_size(max_packet_size);

                dev.transfer_rings[dci as usize] = Some(TransferRingSlot {
                    ring: transfer_ring,
                    _dma: transfer_ring_dma,
                    halted_request: None,
                    halted_attempts: 0,
                    halt_reason: XhciHaltReason::None,
                    soft_retry_trb: None,
                });
                configured_dcis.push(dci);


                let port_speed = dev.location().speed();



                let xhci_interval = if ep.b_interval == 0 {
                    0  // bulk/control transfers have this set to 0
                } else if port_speed == XhciPortSpeed::LOW_SPEED || port_speed == XhciPortSpeed::FULL_SPEED {
                    // full/low speed
                    if ep.b_interval > 0 {
                        let log2 = 31 - (ep.b_interval as u32).leading_zeros();
                        log2 + 3
                    } else {
                        0
                    }
                } else {
                    //high speed and others
                    (ep.b_interval - 1).min(15) as u32
                };


                ctx.set_interval(xhci_interval);

                let transfer_type = ep.bm_attributes & 0b11;
                let is_in = (ep.b_endpoint_address & 0x80) != 0;
                let ep_type = match transfer_type {
                    1 => if is_in { 5 } else { 1 }, // isoch
                    2 => if is_in { 6 } else { 2 }, // bulk
                    3 => if is_in { 7 } else { 3 }, // interrupt
                    a => {
                        kprintln_xhci!(Error, "Invalid ep type {}.", a);
                        continue;
                    },
                };

                let ep_is_isochronous = (ep.bm_attributes & 0b11) == 0b01;
                let error_count = if ep_is_isochronous {
                    0
                } else {
                    3
                };

                //TODO: super speed: take max burst and max ESIT stuff from SuperSpeed endpoint companion descriptor
                let extra = ((ep.w_max_packet_size >> 11) & 0x3) as u32;
                let max_packet_size = (ep.w_max_packet_size & 0x07FF) as u32;
                let is_periodic = (ep.bm_attributes & 0x03) == 1 || (ep.bm_attributes & 0x03) == 3;

                let (max_burst, max_esit_payload) = if is_periodic {
                    (extra, max_packet_size * (extra + 1))
                } else {
                    (0, 0)
                };

                let average_trb_length = if is_periodic {
                    max_esit_payload
                } else {
                    ep.w_max_packet_size as u32
                };

                ctx.set_ep_type(ep_type);
                ctx.set_error_count(error_count);
                ctx.set_max_burst(max_burst);
                ctx.set_avg_trb_len(average_trb_length);
                ctx.set_max_esit_payload(max_esit_payload);
            }
        }

        let slot_context = input_context.slot::<SlotContext>(context_size);
        slot_context.set_context_entries(max_dci);
        input_context.control().add_context(0);

        let deconfigure = false;
        let Ok(phys) = self.issue_configure_endpoint_command(dev.slot_id, dev.input_context_dma.phys.as_u64(), deconfigure) else {
            dev.configuration_state = XhciDeviceConfigurationState::Unconfigured;
            drop(dev);
            complete_request(pending, UsbTransferStatus::Error, 0);
            return;
        };

        kprintln_xhci_debug!( "Sent configure endpoint command.");

        //insert that to device's pending requets, so that we can use it inside command completion handler
        dev.pending_requests.insert(
            TrbPhysAddr(phys.as_u64()),
            pending
        );
    }


    unsafe fn configure_usb_hub(self: &Arc<Self>, device: &Arc<IrqMutex<XhciDevice>>, is_super_speed: bool, pending: Option<Arc<IrqMutex<UsbTransferRequest>>>) {
        let Some(pending) = pending else {
            kprintln_xhci!(Error, "No pending hub descriptor request to configure the hub with.");
            return;
        };

        //the pending request stays locked inside, so a failure is only completed after the block
        let parsed_hub_fields = 'parse: {
            let lock = pending.lock();
            let Some(dma) = lock.dma_buffer.as_ref() else {
                kprintln_xhci!(Error, "Hub descriptor request has no dma buffer.");
                break 'parse None;
            };

            //superspeed hubs dont have TT, their TT think time is 0
            let (num_ports, tt_think_time) = if is_super_speed {
                let desc = dma.as_ref::<Usb3HubDescriptor>();
                (desc.b_nbr_ports, 0)
            } else {
                let Some(desc) = Usb2HubDescriptor::parse_from_dma(dma.as_bytes()) else {
                    kprintln_xhci!(Error, "Failed to parse usb2 hub descriptor.");
                    break 'parse None;
                };
                
                let hub_characteristics = desc.w_hub_characteristics;
                (desc.b_nbr_ports, ((hub_characteristics >> 5) & 0b11) as u8)
            };

            let usb_dev = lock.target_device.clone();
            let Some(device_descriptor) = usb_dev.device_descriptor.get() else {
                kprintln_xhci!(Error, "Hub has no device descriptor.");
                break 'parse None;
            };

            //if b_device_protocol is 2, it means that hub is multi-tt
            Some((num_ports, device_descriptor.b_device_protocol() == 0x02, tt_think_time))
        };

        let Some((number_of_ports, is_multi_tt, tt_think_time)) = parsed_hub_fields else {
            complete_request(pending, UsbTransferStatus::Error, 0);
            return;
        };
        let mut dev = device.lock();
        //only high speed hubs have a TT
        let tt_think_time = if dev.location().is_high_speed() { tt_think_time } else { 0 };
        let slot_id = dev.slot_id;
        let input_context_phys = dev.input_context_dma.phys.as_u64();

        let input_context = dev.input_context_dma.as_mut::<InputContext>();

        //endpoints were already added by the SET_CONFIGURATION Configure Endpoint,
        //this one only updates the hub fields of the slot context
        input_context.control().reset_flags();
        input_context.control().add_context(0);

        let slot_context = input_context.slot::<SlotContext>(self.regs.context_size);
        slot_context.set_hub(true);
        slot_context.set_num_ports(number_of_ports);
        slot_context.set_multi_tt(is_multi_tt);
        slot_context.set_tt_think_time(tt_think_time);

        //sent while holding the device lock, so the completion handler cannot look the
        //request up before it is inserted
        let deconfigure = false;
        match self.issue_configure_endpoint_command(slot_id, input_context_phys, deconfigure) {
            Ok(command_trb) => {
                dev.insert_pending(TrbPhysAddr(command_trb.as_u64()), pending);
            }
            Err(error) => {
                drop(dev);
                kprintln_xhci!(Error, "[SLOT {}] Issuing configure endpoint command for hub failed: {:?}.", slot_id, error);
                complete_request(pending, UsbTransferStatus::Error, 0);
            }
        }
    }

    /// Handles the end of a control transfer, which the controller reports against the Status
    /// Stage TRB that closes the descriptor.
    unsafe fn on_control_transfer_completion(
        self: &Arc<Self>,
        device: &Arc<IrqMutex<XhciDevice>>,
        slot_id: u8,
        event_trb: TrbPhysAddr,
        status: UsbTransferStatus,
        residual: usize,
    ) {

        let (pending, is_descriptor_probe, configuration_state) = {
            let mut dev = device.lock();
            let dci = EP0_DCI;

            //clear errors after transaction error
            if let Some(ring) = dev.transfer_rings[dci as usize].as_mut() {
                if ring.halted_attempts != 0 {
                    ring.halted_attempts = 0;
                    ring.halt_reason = XhciHaltReason::None;
                    ring.soft_retry_trb = None;
                }
            }

            let configuration_state = dev.configuration_state;
            match configuration_state {
                PendingSetConfiguration if status == Completed => {
                    dev.configuration_state = Configured;
                }
                PendingSetConfiguration => {
                    dev.configuration_state = XhciDeviceConfigurationState::Unconfigured;
                }
                PendingHubConfiguration { .. } if status != Completed => {
                    //configured only if hub descriptor read failed
                    dev.configuration_state = Configured;
                }
                _ => {}
            }

            (
                dev.take_pending(event_trb),
                dev.take_descriptor_probe(event_trb),
                configuration_state
            )
        };

        if let PendingHubConfiguration { is_super_speed } = configuration_state && status == Completed {
            self.configure_usb_hub(device, is_super_speed, pending);
            return;
        }

        if let Some(request) = pending {
            complete_request(request, status, residual);
            return;
        }

        if is_descriptor_probe {
            self.finish_max_packet_size_probe(device, slot_id, status);
            return;
        }

        kprintln_xhci!(
            Warn,
            "[SLOT {}] Control transfer finished with nothing waiting for it.",
            slot_id
        );
    }

    /// Handles the end of a bulk or interrupt transfer.
    fn on_data_transfer_completion(
        &self,
        device: &Arc<IrqMutex<XhciDevice>>,
        slot_id: u8,
        event_trb: TrbPhysAddr,
        status: UsbTransferStatus,
        residual: usize,
        endpoint_dci: u8
    ) {
        let request = {
            let mut dev = device.lock();

            //clear errors after transaction error
            if let Some(ring) = dev.transfer_rings[endpoint_dci as usize].as_mut() {
                if ring.halted_attempts != 0 {
                    ring.halted_attempts = 0;
                    ring.halt_reason = XhciHaltReason::None;
                    ring.soft_retry_trb = None;
                }
            }

            let Some(request) = dev.take_pending(event_trb) else {
                kprintln_xhci!(
                Warn,
                "[SLOT {}] Data transfer finished with nothing waiting for it.",
                slot_id
            );
                return;
            };
            request
        };

        complete_request(request, status, residual);
    }

    /// Finishes enumeration once the device has reported its EP0 max packet size.
    unsafe fn finish_max_packet_size_probe(
        self: &Arc<Self>,
        device: &Arc<IrqMutex<XhciDevice>>,
        slot_id: u8,
        status: UsbTransferStatus,
    ) {
        let location = device.lock().location();
        let port = location.root_port();

        if status != UsbTransferStatus::Completed {
            kprintln_xhci!(
                Error,
                "[SLOT {}] [PORT {}] Reading the device descriptor for the max packet size failed.",
                slot_id,
                port
            );
            self.disable_device_slot(location, slot_id);
            return;
        }

        let reported = device.lock().reported_max_packet_size_0();
        let Some(max_packet_size) = reported.and_then(|value| max_packet_size_0(location.speed(), value))
        else {
            kprintln_xhci!(
                Warn,
                "[SLOT {}] Device reported an unusable EP0 max packet size, keeping the programmed one.",
                slot_id
            );
            self.register_with_usb_core(slot_id);
            return;
        };

        let input_context_phys = {
            let mut dev = device.lock();
            let input_context = dev.input_context_mut();
            let ep_0 = input_context.endpoint::<EndpointContext>(2, self.regs.context_size);
            let programmed = ep_0.get_max_packet_size();

            if programmed == max_packet_size {
                None
            } else {
                kprintln_xhci_debug!(
                    "[SLOT {}] Correcting EP0 max packet size from {} to {}.",
                    slot_id,
                    programmed,
                    max_packet_size
                );
                ep_0.set_max_packet_size(max_packet_size);

                let control = input_context.control();
                control.reset_flags();
                control.add_context(1);

                Some(dev.input_context_dma.phys.as_u64())
            }
        };

        let Some(input_context_phys) = input_context_phys else {
            self.register_with_usb_core(slot_id);
            return;
        };


        self.issue_evaluate_context_command(slot_id, input_context_phys);
    }

    fn issue_configure_endpoint_command(
        &self,
        slot_id: u8,
        input_context_phys: u64,
        deconfigure: bool,
    ) -> Result<PhysAddr, RingError> {
        let mut configure_endpoint_trb = ConfigureEndpointCommandTrb::new();
        configure_endpoint_trb.set_slot_id(slot_id);
        configure_endpoint_trb.set_input_context_pointer(input_context_phys);
        configure_endpoint_trb.set_deconfigure(deconfigure);

        let result = self.send_command(*configure_endpoint_trb.raw(), CommandContext::Empty);

        if let Err(error) = &result {
            kprintln_xhci!(
                Error,
                "[SLOT {}] Sending configure endpoint command failed: {:?}",
                slot_id,
                error
            );
        }

        result
    }

    unsafe fn issue_evaluate_context_command(self: &Arc<Self>, slot_id: u8, input_context_phys: u64) -> Option<PhysAddr> {
        let mut evaluate_context_trb = EvaluateContextCmdTrb::new();
        evaluate_context_trb.set_slot_id(slot_id);
        evaluate_context_trb.set_input_context_pointer(input_context_phys);

        let addr = self.send_command(*evaluate_context_trb.raw(), CommandContext::Empty);

        if let Err(error) = addr {
            kprintln_xhci!(
                Error,
                "[SLOT {}] Sending evaluate context command failed: {:?}",
                slot_id,
                error
            );

            let location = self.device_from_slot_id(slot_id).map(|device| device.lock().location());
            if let Some(location) = location {
                self.disable_device_slot(location, slot_id);
            }
            None
        } else {
            addr.ok()
        }
    }

    /// Hands a fully addressed device over to layer 2.
    fn register_with_usb_core(self: &Arc<XHCI>, slot_id: u8) {
        let controller: Weak<dyn UsbHostController> = Arc::downgrade(self) as _;

        let Some(device) = self.device_from_slot_id(slot_id) else {
            kprintln_xhci!(Error, "[SLOT {}] No device found to register in usb core.", slot_id);
            return;
        };
        let location = device.lock().location();
        let port_speed = UsbSpeed::from_xhci_port_speed(location.speed());
        let port = location.port_on_parent();

        let parent_hub_slot_id = location.parent_hub_slot_id();

        //the device has its address and the max packet size probe is done, it left address 0
        if let Some(parent_hub_slot_id) = parent_hub_slot_id {
            self.release_default_address(parent_hub_slot_id, port as u16);
        }

        schedule_soon(move || {
            let parent_hub = parent_hub_slot_id.and_then(|hub_slot_id| usb_find_device(&controller, hub_slot_id));
            if parent_hub_slot_id.is_some() && parent_hub.is_none() {
                kprintln_xhci!(Warn, "[SLOT {}] Parent hub slot {:?} is not registered in usb core.", slot_id, parent_hub_slot_id);
            }
            usb_register_device(slot_id, controller, port, port_speed, parent_hub);
        });
    }

    //==============================================================================
    //  INITIALIZATION
    //==============================================================================
    fn register_interrupt_handlers(&self) -> Result<(), PciDeviceInitError> {
        let vectors: [InterruptVector; 2] = match &self.interrupt_config {
            XhciInterruptConfig::Msix {
                command_vector,
                transfer_vector,
                ..
            } => [*command_vector, *transfer_vector],
            XhciInterruptConfig::Msi { vector, .. } => [*vector, *vector],
        };

        for (index, interrupter) in self.interrupters.iter().enumerate() {
            let context = Arc::into_raw(interrupter.clone()) as usize;

            if !register_handler_with_context(vectors[index], xhci_irq_handler, context) {
                unsafe { drop(Arc::from_raw(context as *const XhciInterrupter)) };
                return Err(InsufficientMsixVectors);
            }
        }

        Ok(())
    }

    fn cancel_request_for_device(&self, slot_id: u8, dci: u8) -> Result<(), RingError> {
        let mut stop_cmd = StopEndpointCommandTrb::new();
        stop_cmd.set_slot_id(slot_id);
        stop_cmd.set_endpoint_id(dci);
        stop_cmd.set_suspend(false);

        self.send_command(*stop_cmd.raw(), CommandContext::Empty)
            .map(|_| ())
    }
}

/// Turns the `bMaxPacketSize0` field of a device descriptor into a byte count.
/// SuperSpeed devices report the size as a power of two exponent, every other speed reports the size directly.
fn max_packet_size_0(port_speed: u8, reported: u8) -> Option<u32> {
    const SUPER_SPEED: u8 = 4;

    if port_speed == SUPER_SPEED {
        return (reported == 9).then_some(512);
    }

    matches!(reported, 8 | 16 | 32 | 64).then_some(reported as u32)
}

/// Get status stage TRB that follows a data stage TRB on EP0
unsafe fn status_stage_after(data_stage_trb: TrbPhysAddr) -> TrbPhysAddr {
    let status_stage_trb = TrbPhysAddr(data_stage_trb.0 + size_of::<Trb>() as u64);
    let next_trb = Trb::from_trb_phys_addr(status_stage_trb);
    if next_trb.trb_type() == Trb::TRB_LINK {
        //ring segment pointer, lower 4 bits are reserved
        return TrbPhysAddr(next_trb.parameter() & !0xF);
    }

    status_stage_trb
}

fn complete_all_requests_disconnected(device: &Arc<IrqMutex<XhciDevice>>) {
    let requests = device.lock().take_all_requests();
    for request in requests {
        complete_request(request, UsbTransferStatus::Disconnected, 0);
    }
}

/// Applies a completion to a request and runs its callback with no driver lock held.
fn complete_request(
    request: Arc<IrqMutex<UsbTransferRequest>>,
    status: UsbTransferStatus,
    residual: usize,
) {
    let callback = {
        let mut req = request.lock();
        req.status = status;
        req.bytes_transferred = req.data_buffer_length.saturating_sub(residual);
        req.completion_callback
    };

    if let Some(callback) = callback {
        schedule_soon(move || {
            callback(request);
        });
    }
}

//==================================================================================================
//  CONTROLLER REGISTRY
//==================================================================================================

static XHCI_CONTROLLERS: IrqMutex<Vec<Arc<XHCI>>> = IrqMutex::new(Vec::new());
static NEXT_XHCI_ID: AtomicUsize = AtomicUsize::new(0);

fn xhci_by_id(xhci_id: usize) -> Option<Arc<XHCI>> {
    XHCI_CONTROLLERS
        .lock()
        .iter()
        .find(|xhci| xhci.id == xhci_id)
        .cloned()
}

fn defer_with_xhci<F>(xhci_id: usize, delay_ms: u64, f: F)
where
    F: FnOnce(&Arc<XHCI>) + Send + 'static,
{
    let xhci_function = move || {
        if let Some(xhci) = xhci_by_id(xhci_id) {
            f(&xhci);
        }
    };

    if delay_ms == 0 {
        schedule_soon(xhci_function);
        return;
    }

    schedule_with_timeout(delay_ms, xhci_function);
}

//==================================================================================================
//  PORT SCHEDULING
//==================================================================================================
const USB2_DEBOUNCE_MS: u64 = 100;
const PORT_RESET_TIMEOUT_MS: u64 = 500;
const PORT_RESUME_TIMEOUT_MS: u64 = 20;
const PORT_RESET_MAX_ATTEMPTS: u8 = 3;
const PORT_RESUME_TO_REXIT_MS: u64 = 20;
const PORT_REXIT_POLL_MS: u64 = 2;

fn schedule_debounce(xhci: &XHCI, port: u8, generation: usize) {
    defer_with_xhci(xhci.id, USB2_DEBOUNCE_MS, move |xhci| {
        let mut ports = xhci.ports.lock();

        if !matches!(ports.state(port), PortState::Debounce { generation: g } if g == generation) {
            return;
        }

        let portsc = xhci.regs.portsc(port);

        if !portsc.ccs_read() {
            ports.set_state(port, PortState::Idle);
        } else if portsc.pls_read() == U3 {
            unsafe { xhci.resume_port(&mut ports, port) };
        } else {
            kprintln_xhci_debug!( "[PORT {}] Debounce elapsed, resetting port.", port);
            ports.set_state(port, PortState::ResetInProgress { attempts: 1 });
            schedule_reset_timeout(xhci, port, 1);
            xhci.regs.portsc_issue_reset(port);
        }
    });
}

fn schedule_reset_timeout(xhci: &XHCI, port: u8, current_attempt: u8) {
    defer_with_xhci(xhci.id, PORT_RESET_TIMEOUT_MS, move |xhci| {
        let mut ports = xhci.ports.lock();

        //if a port completed the reset, it moved its state on
        let PortState::ResetInProgress { attempts } = ports.state(port) else {
            return;
        };

        if attempts != current_attempt {
            return;
        }

        let portsc = xhci.regs.portsc(port);

        if portsc.ccs_read() && attempts < PORT_RESET_MAX_ATTEMPTS {
            kprintln_xhci!(Warn, "Port {} reset timed out, retry {}", port, attempts + 1);
            ports.set_state(
                port,
                PortState::ResetInProgress {
                    attempts: attempts + 1,
                },
            );
            schedule_reset_timeout(xhci, port, attempts + 1);
            xhci.regs.portsc_issue_reset(port);
        } else {
            kprintln_xhci!(
                Warn,
                "Port {} reset timed out fatally. PORTSC={:#010x}",
                port,
                portsc.raw()
            );
            ports.set_state(port, PortState::Idle);
        }
    });
}

fn schedule_resume_to_rexit(xhci: &XHCI, port: u8) {
    defer_with_xhci(xhci.id, PORT_RESUME_TO_REXIT_MS, move |xhci| {
        let mut ports = xhci.ports.lock();

        if !matches!(
            ports.state(port),
            PortState::Resuming {
                phase: ResumePhase::Resume
            }
        ) {
            return;
        }

        xhci.regs.portsc_set_link_state(port, U0);
        kprintln_xhci_debug!( "[PORT {}] Transitioning port to RExit state.", port);

        ports.set_state(
            port,
            PortState::Resuming {
                phase: ResumePhase::RExit,
            },
        );

        schedule_rexit_poll(xhci, port, timer_lapic_uptime_ms());
    });
}

fn schedule_rexit_poll(xhci: &XHCI, port: u8, rexit_start_ms: u64) {
    defer_with_xhci(xhci.id, PORT_REXIT_POLL_MS, move |xhci| {
        let mut ports = xhci.ports.lock();

        if !matches!(
            ports.state(port),
            PortState::Resuming {
                phase: ResumePhase::RExit
            }
        ) {
            kprintln_xhci!(
                Error,
                "[PORT {}] Invalid port state {:?} inside rexit poll scheduler.",
                port,
                ports.state(port)
            );
            return;
        }

        let portsc = xhci.regs.portsc(port);
        let now = timer_lapic_uptime_ms();

        if portsc.pls_read() == U0 {
            ports.set_state(port, PortState::ResetInProgress { attempts: 1 });
            schedule_reset_timeout(xhci, port, 1);
            xhci.regs.portsc_issue_reset(port);
        } else if now.wrapping_sub(rexit_start_ms) >= PORT_RESUME_TIMEOUT_MS {
            kprintln_xhci!(
                Warn,
                "Port {} stuck leaving resume (PLS={:?})",
                port,
                portsc.pls_read()
            );
            ports.set_state(port, PortState::Idle);
        } else {
            schedule_rexit_poll(xhci, port, rexit_start_ms);
        }
    });
}

fn xhci_init_port_states(xhci: &Arc<XHCI>) {
    let mut ports = xhci.ports.lock();

    for port in 1..=xhci.regs.max_ports as u8 {
        let portsc = xhci.regs.portsc(port);
        if !portsc.ccs_read() {
            continue;
        }

        let Some(port_info) = xhci.regs.port_info(port) else {
            continue;
        };

        if port_info.protocol == Usb2 {
            kprintln_xhci!(
                Info,
                "Startup: Initializing USB2 device already present on port {} (PLS={:?}).",
                port,
                portsc.pls_read()
            );

            xhci.regs.portsc_ack_changes(port, portsc);

            ports.set_state(port, PortState::Debounce { generation: 0 });
            schedule_debounce(xhci, port, 0);
        } else {
            kprintln_xhci!(
                Info,
                "Startup: Initializing USB3 device already present on port {} (PLS={:?}).",
                port,
                portsc.pls_read()
            );

            //first, check if port was successfully enabled
            if portsc.ped_read() {
                xhci.regs.portsc_ack_changes(port, portsc);
                ports.set_state(port, PortState::Enabled);

                //on usb3 reset is skipped, so enable slot already
                xhci.issue_enable_slot_command(port, &mut *ports);
            } else {
                kprintln_xhci!(Error, "Startup: USB3 device on port {} failed to perform hardware initialization.", port);
                ports.set_state(port, PortState::Idle);
                continue;
            }
        }
    }
}

//==================================================================================================
//  DEVICE INITIALIZATION
//==================================================================================================

impl PciDeviceInitializer for XHCI {
    fn initialize(dev: PciDevice) -> Result<(), PciDeviceInitError> {
        let bar = PciBAR::get(&dev, 0);

        if bar.bar_type() == &BarType::Io {
            return Err(InvalidBarType);
        }

        dev.enable_pci_mmio_and_bus_mastering();

        unsafe {
            let iomap = bar.ioremap_checked();
            let cap_base = iomap.virt_addr;

            let cap_length = mmio_read::<u8>(cap_base, CAP_REG_CAPLENGTH as u64);
            let operational_base = cap_base.add(cap_length as u64);

            let runtime_offset = mmio_read::<u32>(cap_base, CAP_REG_RTSOFF as u64) as u64;
            let runtime_base =
                VirtAddr::new((cap_base.as_u64() + runtime_offset) & RUNTIME_BASE_ALIGNMENT_MASK);

            let hccparams1 = mmio_read::<u32>(cap_base, CAP_REG_HCCPARAMS1 as u64);
            let ext_cap_address = first_ext_cap_addr(cap_base, hccparams1);
            xhci_legacy_handoff(ext_cap_address);

            xhci_stop_controller(operational_base)?;
            xhci_reset_controller(operational_base)?;

            let hcsparams1 = mmio_read::<u32>(cap_base, CAP_REG_HCSPARAMS1 as u64);
            let hccparams1 = mmio_read::<u32>(cap_base, CAP_REG_HCCPARAMS1 as u64);

            if (hccparams1 & AC64_FLAG) == 0 {
                return Err(Xhci64BitAddressingUnsupported);
            }
            let page_size = mmio_read::<u32>(operational_base, OP_REG_PAGESIZE as u64);
            if (page_size & PAGESIZE_4KB_FLAG) == 0 {
                return Err(XhciUnsupportedPageSize);
            }
            let max_interrupters = (hcsparams1 & MAX_INTERRUPTERS_MASK) >> MAX_INTERRUPTERS_SHIFT;

            //enable all slots
            let max_slots = hcsparams1 & MAX_SLOTS_MASK;
            let max_ports = ((hcsparams1 & MAX_PORTS_MASK) >> MAX_PORTS_SHIFT) as usize;

            let config_reg = mmio_read::<u32>(operational_base, OP_REG_CONFIG as u64);
            mmio_write::<u32>(
                operational_base,
                OP_REG_CONFIG as u64,
                config_reg | max_slots,
            );

            let context_size = if (hccparams1 & CONTEXT_SIZE_64_BYTE_FLAG) != 0 {
                CONTEXT_SIZE_64_BYTES
            } else {
                CONTEXT_SIZE_32_BYTES
            };

            let dcbaa_dma = dma_alloc_zeroed(size_of::<Dcbaa>(), PageSize::SIZE_4KB as usize)
                .ok_or(PciDeviceInitError::DmaAllocationFailure)?;
            kprintln_xhci_debug!( "Allocated DMA for dcbaa at phys{:#011x}; virt: {:#011x} with align {}",
                dcbaa_dma.phys, dcbaa_dma.virt, dcbaa_dma.layout.align());

            let mut dcbaa = DcbaaOwner::new(dcbaa_dma);
            mmio_write::<u64>(
                operational_base,
                OP_REG_DCBAAP as u64,
                dcbaa.phys().as_u64(),
            );

            let scratchpad = xhci_alloc_scratchpad(cap_base, &mut dcbaa)?;

            let (command_ring_dma, command_ring_trbs) = TrbRing::dma_alloc(COMMAND_RING_TRBS)
                .ok_or(PciDeviceInitError::DmaAllocationFailure)?;

            kprintln_xhci_debug!( "Allocated DMA for command ring at phys{:#011x}; virt: {:#011x} with align {}",
                command_ring_dma.phys,
                command_ring_dma.virt,
                command_ring_dma.layout.align()
            );

            let command_ring = CommandRing::new(command_ring_trbs, command_ring_dma.phys)
                .ok_or(PciDeviceInitError::XhciCommandRingInitFailure)?;
            mmio_write::<u64>(
                operational_base,
                OP_REG_CRCR as u64,
                (command_ring_dma.phys.as_u64() & !COMMAND_RING_RESERVED_BITS)
                    | COMMAND_RING_CYCLE_STATE,
            );

            let interrupt_config = xhci_configure_interrupts(&dev, max_interrupters)?;


            let primary = xhci_setup_interrupter(
                operational_base,
                runtime_base,
                PRIMARY_INTERRUPTER,
                XhciInterrupterKind::Primary,
                "primary",
            )?;

            //setup secondary interrupter only if msix is found
            let interrupters: Vec<Arc<XhciInterrupter>> = match interrupt_config {
                XhciInterruptConfig::Msix { .. } => Vec::from([
                    primary,
                    xhci_setup_interrupter(
                        operational_base,
                        runtime_base,
                        TRANSFER_INTERRUPTER,
                        XhciInterrupterKind::Transfer,
                        "transfer",
                    )?,
                ]),
                XhciInterruptConfig::Msi { .. } => Vec::from([primary]),
            };

            let transfer_interrupter_target = if interrupters.len() > 1 {
                TRANSFER_INTERRUPTER as u16
            } else {
                PRIMARY_INTERRUPTER as u16
            };

            let ext_cap_address = first_ext_cap_addr(cap_base, hccparams1);

            //fix for intel panther point chipset - switch over usb2 ports to xhci
            if dev.vendor_id() == PciVendor::INTEL {
                dev.usb_intel_enable_xhci_ports();
            }
            let supported_protocols = parse_xhci_supported_protocols(ext_cap_address, max_ports);
            xhci_enable_usb3_port_power(operational_base, &supported_protocols);

            let doorbell_offset = mmio_read::<u32>(cap_base, CAP_REG_DBOFF as u64) & DOORBELL_OFFSET_MASK;

            let xhci_arc = Arc::new(XHCI {
                regs: XhciRegs {
                    cap_base,
                    operational_base,
                    runtime_base,
                    doorbell_offset,
                    context_size,
                    max_slots,
                    max_ports,
                    supported_protocols,
                },

                pci_device: dev,
                dcbaa: IrqMutex::new(dcbaa),
                commands: IrqMutex::new(CommandQueue::new(command_ring_dma, command_ring)),
                devices: IrqMutex::new(BTreeMap::new()),
                ports: IrqMutex::new(PortTable::new()),
                interrupters,
                interrupt_config,
                transfer_interrupter_target,
                _scratchpad: scratchpad,
                id: NEXT_XHCI_ID.fetch_add(1, Ordering::Relaxed),
                default_address: IrqMutex::new(UsbDefaultAddressSemaphore::new()),
            });

            for interrupter in &xhci_arc.interrupters {
                interrupter.set_controller(&xhci_arc);
            }

            XHCI_CONTROLLERS.lock().push(xhci_arc.clone());
            xhci_arc.register_interrupt_handlers()?;

            xhci_start_controller(operational_base)?;
            xhci_init_port_states(&xhci_arc);

            kprintln_ok!("Initialized xHCI controller ({:#06x}).", xhci_arc.pci_device.device_id());
        }
        Ok(())
    }
}


fn xhci_endpoint_address_to_dci(b_endpoint_address: u8) -> u8 {
    let endpoint_num = b_endpoint_address & 0x0F;
    if endpoint_num == 0 {
        return EP0_DCI;
    }
    let is_in = (b_endpoint_address & 0x80) != 0;
    let dci = (endpoint_num * 2) + if is_in { 1 } else { 0 };

    dci
}

impl UsbHostController for XHCI {
    fn submit_request(&self, request: Arc<IrqMutex<UsbTransferRequest>>) -> Result<(), &'static str> {
        let (slot_id, dci, setup_packet, dma_buffer, buffer_length) = {
            let req = request.lock();

            let phys_dma_addr = match req.dma_buffer.as_ref() {
                None => None,
                Some(x) => Some(x.phys.as_u64())
            };

            (
                req.target_device.hardware_id,
                xhci_endpoint_address_to_dci(req.endpoint_address),
                req.setup_packet,
                phys_dma_addr,
                req.data_buffer_length,
            )
        };

        let dev = self
            .device_from_slot_id(slot_id)
            .ok_or("Tried submitting a request to invalid hardware id device!")?;

        let interrupter_target = self.transfer_interrupter_target;

        let setup_packet = if dci == EP0_DCI {
            Some(
                setup_packet
                    .ok_or("Cannot issue request - ep0 specified and no setup packet provided.")?,
            )
        } else {
            None
        };

        if let Some(setup) = setup_packet {
            //a SET_CONFIGURATION that is already pending is a retry of its TD (e.g. after
            //babble), its configure endpoint command was already done
            let is_set_configuration_retry =
                dev.lock().configuration_state == PendingSetConfiguration;

            //for the SET_CONFIGURATION request, first we need to send a configure endpoint
            //trb before we issue the request
            let is_set_configuration_request = setup.b_request == 0x09 && setup.bm_request_type == 0x00;
            if  is_set_configuration_request && !is_set_configuration_retry {
                dev.lock().configuration_state = PendingSetConfiguration;
                kprintln_xhci_debug!( "Set device to pending set configuration.");

                unsafe { self.on_pending_set_configuration(request, &dev) };
                return Ok(());
            } else if (setup.w_value >> 8) == 0x2A && setup.b_request == 0x06 {
                //usb3 hub and GET_DESCRIPTOR
                let is_super_speed = true;
                dev.lock().configuration_state = PendingHubConfiguration {is_super_speed};
            } else if (setup.w_value >> 8) == 0x29 && setup.b_request == 0x06 {
                //usb2 hub and GET_DESCRIPTOR
                let is_super_speed = false;
                dev.lock().configuration_state = PendingHubConfiguration {is_super_speed};
            }
        }

        let should_ring_doorbell = {
            let mut dev_lock = dev.lock();
            let issued = match setup_packet {
                Some(setup) => unsafe {
                    dev_lock.ep0_issue_request(
                        interrupter_target,
                        setup.bm_request_type,
                        setup.b_request,
                        buffer_length,
                        setup.w_value,
                        setup.w_index,
                        dma_buffer,
                    )
                },
                None => unsafe {
                    dev_lock.issue_normal_transfer(
                        interrupter_target,
                        dci,
                        dma_buffer,
                        buffer_length
                    )
                },
            };

            let trb_phys = issued.map_err(|_| "Failed to enqueue the transfer TRBs.")?;
            dev_lock.insert_pending(trb_phys, request.clone());

            //interrupt IN is meant to wait forever, only control transfers get a timeout
            if dci == EP0_DCI {
                self.start_control_transfer_timeout(slot_id, trb_phys);
            }

            //while a halted request waits for Set TR Dequeue, a doorbell would restart the endpoint
            //and make Set TR Dequeue fail; on_set_dequeue_ptr_completion rings it afterwards
            dev_lock.transfer_rings
                .get(dci as usize)
                .and_then(|ring| ring.as_ref())
                .is_none_or(|ring| ring.halted_request.is_none())
        };

        if should_ring_doorbell {
            self.regs.ring_doorbell(slot_id, dci, 0);
        }

        Ok(())
    }

    fn cancel_request(&self, request: Arc<IrqMutex<UsbTransferRequest>>) -> Result<(), &'static str> {
        //TODO: implement this with all the stuff inside command completion event
        Err("not implemented yet")
        // let req = request.lock();
        // let slot_id = req.target_device.hardware_id;
        // self.cancel_request_for_device(slot_id, enpoint_address_to_dci(req.endpoint_address));
        // self.ring_global_doorbell();
    }

    fn device_address(&self, hardware_id: u8) -> Option<u8> {
        let device = self.device_from_slot_id(hardware_id)?;
        let dev = device.lock();

        //the address assigned by Address Device lives in the output slot context
        Some(dev.output_context().slot().get_usb_address())
    }

    fn enumerate_device_behind_hub(&self, hub: &Arc<UsbDevice>, hub_port: u8, speed: UsbSpeed) -> Result<(), &'static str> {
        let hub_slot_id = hub.hardware_id;
        let hub_device = self.device_from_slot_id(hub_slot_id).ok_or("Hub has no slot on this controller.")?;

        let (hub_location, is_multi_tt) = {
            let hub_device = hub_device.lock();
            (hub_device.location(), hub_device.output_context().slot().is_multi_tt())
        };

        let location = hub_location
            .behind_hub(hub_slot_id, is_multi_tt, hub_port, speed.to_xhci_slot_context_speed())
            .ok_or("Device is deeper than the 5 hub tiers a route string can address.")?;

        kprintln_xhci_debug!(
            "[SLOT {}] Enumerating device on hub port {} at [{}], speed {:?}, behind TT={}.",
            hub_slot_id,
            hub_port,
            location,
            speed,
            location.is_behind_transaction_translator()
        );

        self.send_enable_slot_command(location)
            .map_err(|_| "Sending Enable Slot for the device behind the hub failed.")
    }

    fn disconnect_device(&self, hardware_id: u8) -> Result<(), &'static str> {
        self.disconnect_device_by_slot(hardware_id)
    }

    fn acquire_default_address(&self, hub: &Arc<UsbDevice>, hub_port: u16) -> bool {
        let is_acquired = self.default_address.lock().acquire_or_wait(hub, hub_port);
        if is_acquired {
            self.start_default_address_timeout(hub.hardware_id, hub_port);
        }
        is_acquired
    }

    fn release_default_address(&self, hub_hardware_id: u8, hub_port: u16) {
        let next = self.default_address.lock().release(hub_hardware_id, hub_port);
        self.hand_default_address_to(next);
    }
}

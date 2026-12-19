use crate::drivers::pci::pci_device::{PciDevice, PciDeviceInitError, PciDeviceInitializer};
#[allow(dead_code)]
pub struct UHCI {

}

impl PciDeviceInitializer for UHCI {
    fn initialize(pci_device: PciDevice) -> Result<(), PciDeviceInitError> {
        Ok(())
    }
}

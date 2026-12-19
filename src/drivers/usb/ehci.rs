use crate::drivers::pci::pci_device::{PciDevice, PciDeviceInitError, PciDeviceInitializer};

pub struct EHCI {
    
}



impl PciDeviceInitializer for EHCI {
    fn initialize(pci_device: PciDevice) -> Result<(), PciDeviceInitError> {
        Ok(())
    }
}

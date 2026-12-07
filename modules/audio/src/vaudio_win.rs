//! User-mode IOCTL client matching `drivers/windows-vaudio/include/omniput_vaudio_ioctl.h`.

#[allow(dead_code)]
pub const FILE_DEVICE_OMNIPUT_VAUDIO: u32 = 0x0000_8321;
#[allow(dead_code)]
pub const OMNIPUT_VAUDIO_MAX_NAME_LEN: usize = 64;

const fn ctl_code(device_type: u32, function: u32, method: u32, access: u32) -> u32 {
    (device_type << 16) | (access << 14) | (function << 2) | method
}

const METHOD_BUFFERED: u32 = 0;
const FILE_ANY_ACCESS: u32 = 0;
const FILE_READ_ACCESS: u32 = 1;
const FILE_WRITE_ACCESS: u32 = 2;

#[allow(dead_code)]
pub const IOCTL_OMNIPUT_VAUDIO_GET_STATUS: u32 = ctl_code(
    FILE_DEVICE_OMNIPUT_VAUDIO,
    0x800,
    METHOD_BUFFERED,
    FILE_ANY_ACCESS,
);
#[allow(dead_code)]
pub const IOCTL_OMNIPUT_VAUDIO_CREATE_ENDPOINT: u32 = ctl_code(
    FILE_DEVICE_OMNIPUT_VAUDIO,
    0x801,
    METHOD_BUFFERED,
    FILE_WRITE_ACCESS,
);
#[allow(dead_code)]
pub const IOCTL_OMNIPUT_VAUDIO_DESTROY_ENDPOINT: u32 = ctl_code(
    FILE_DEVICE_OMNIPUT_VAUDIO,
    0x802,
    METHOD_BUFFERED,
    FILE_WRITE_ACCESS,
);
#[allow(dead_code)]
pub const IOCTL_OMNIPUT_VAUDIO_READ_PCM: u32 = ctl_code(
    FILE_DEVICE_OMNIPUT_VAUDIO,
    0x803,
    METHOD_BUFFERED,
    FILE_READ_ACCESS,
);
#[allow(dead_code)]
pub const IOCTL_OMNIPUT_VAUDIO_WRITE_PCM: u32 = ctl_code(
    FILE_DEVICE_OMNIPUT_VAUDIO,
    0x804,
    METHOD_BUFFERED,
    FILE_WRITE_ACCESS,
);

#[allow(dead_code)]
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointKind {
    Render = 1,
    Capture = 2,
}

#[allow(dead_code)]
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct VaudioStatus {
    pub protocol_version: u32,
    pub active_endpoints: u32,
}

#[allow(dead_code)]
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct CreateEndpointReq {
    pub kind: u32,
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub friendly_name: [u16; OMNIPUT_VAUDIO_MAX_NAME_LEN],
}

#[allow(dead_code)]
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct CreateEndpointResp {
    pub endpoint_id: u32,
}

#[allow(dead_code)]
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct DestroyEndpointReq {
    pub endpoint_id: u32,
}

#[allow(dead_code)]
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct PcmChunkHeader {
    pub endpoint_id: u32,
    pub byte_count: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioctl_abi_sizes_match_c_header() {
        assert_eq!(size_of::<VaudioStatus>(), 8);
        assert_eq!(size_of::<CreateEndpointReq>(), 140);
        assert_eq!(size_of::<CreateEndpointResp>(), 4);
        assert_eq!(size_of::<DestroyEndpointReq>(), 4);
        assert_eq!(size_of::<PcmChunkHeader>(), 8);
        assert_eq!(IOCTL_OMNIPUT_VAUDIO_GET_STATUS, 0x8321_2000);
        assert_eq!(IOCTL_OMNIPUT_VAUDIO_CREATE_ENDPOINT, 0x8321_A004);
    }
}

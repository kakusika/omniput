#ifndef OMNIPUT_VAUDIO_IOCTL_H
#define OMNIPUT_VAUDIO_IOCTL_H

#ifdef _KERNEL_MODE
#include <ntddk.h>
#else
#include <stdint.h>
#include <winioctl.h>
#endif

#define OMNIPUT_VAUDIO_DEVICE_NAME     L"\\Device\\OmniputVaudio"
#define OMNIPUT_VAUDIO_SYMLINK_NAME    L"\\DosDevices\\OmniputVaudio"
#define OMNIPUT_VAUDIO_USER_PATH       L"\\\\.\\OmniputVaudio"

#define OMNIPUT_VAUDIO_PROTOCOL_VER    1u
#define OMNIPUT_VAUDIO_MAX_NAME_LEN    64
#define OMNIPUT_VAUDIO_MAX_PCM_BYTES   (48000 * 2 * 2 / 10) /* 100ms stereo i16 */

#define FILE_DEVICE_OMNIPUT_VAUDIO     0x00008321u

#define IOCTL_OMNIPUT_VAUDIO_GET_STATUS \
    CTL_CODE(FILE_DEVICE_OMNIPUT_VAUDIO, 0x800, METHOD_BUFFERED, FILE_ANY_ACCESS)

#define IOCTL_OMNIPUT_VAUDIO_CREATE_ENDPOINT \
    CTL_CODE(FILE_DEVICE_OMNIPUT_VAUDIO, 0x801, METHOD_BUFFERED, FILE_WRITE_ACCESS)

#define IOCTL_OMNIPUT_VAUDIO_DESTROY_ENDPOINT \
    CTL_CODE(FILE_DEVICE_OMNIPUT_VAUDIO, 0x802, METHOD_BUFFERED, FILE_WRITE_ACCESS)

#define IOCTL_OMNIPUT_VAUDIO_READ_PCM \
    CTL_CODE(FILE_DEVICE_OMNIPUT_VAUDIO, 0x803, METHOD_BUFFERED, FILE_READ_ACCESS)

#define IOCTL_OMNIPUT_VAUDIO_WRITE_PCM \
    CTL_CODE(FILE_DEVICE_OMNIPUT_VAUDIO, 0x804, METHOD_BUFFERED, FILE_WRITE_ACCESS)

typedef enum _OMNIPUT_ENDPOINT_KIND {
    OMNIPUT_ENDPOINT_RENDER  = 1, /* Virtual speaker: Windows apps write, omniput-audio reads */
    OMNIPUT_ENDPOINT_CAPTURE = 2  /* Virtual mic: omniput-audio writes, Windows apps read */
} OMNIPUT_ENDPOINT_KIND;

#pragma pack(push, 1)

typedef struct _OMNIPUT_VAUDIO_STATUS {
    uint32_t protocol_version;
    uint32_t active_endpoints;
} OMNIPUT_VAUDIO_STATUS;

typedef struct _OMNIPUT_CREATE_ENDPOINT_REQ {
    uint32_t kind;          /* OMNIPUT_ENDPOINT_KIND */
    uint32_t sample_rate;   /* e.g. 48000 */
    uint16_t channels;      /* 1 or 2 */
    uint16_t bits_per_sample; /* 16 */
    uint16_t friendly_name[OMNIPUT_VAUDIO_MAX_NAME_LEN]; /* UTF-16LE, NUL-terminated */
} OMNIPUT_CREATE_ENDPOINT_REQ;

typedef struct _OMNIPUT_CREATE_ENDPOINT_RESP {
    uint32_t endpoint_id;
} OMNIPUT_CREATE_ENDPOINT_RESP;

typedef struct _OMNIPUT_DESTROY_ENDPOINT_REQ {
    uint32_t endpoint_id;
} OMNIPUT_DESTROY_ENDPOINT_REQ;

typedef struct _OMNIPUT_PCM_HEADER {
    uint32_t endpoint_id;
    uint32_t byte_count;
    /* Followed immediately by `byte_count` bytes of interleaved i16LE PCM. */
} OMNIPUT_PCM_HEADER;

#pragma pack(pop)

#endif /* OMNIPUT_VAUDIO_IOCTL_H */

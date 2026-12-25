#pragma once
// Interface between the driver and `modules/tablet/src/vpen.rs`.
//
// The device exists only in software and never meets a USB bus, so these IDs
// belong to no registered vendor.
#define VPEN_VID       0xFEED
#define VPEN_PID       0x7065
#define REPORT_ID_PEN  1
#define REPORT_ID_FEED 2

#pragma pack(push, 1)
typedef struct _PEN_REPORT {
    UCHAR  ReportId;
    UCHAR  Switches; // from bit 0: tip, barrel, invert, eraser, in range, second barrel
    USHORT X;        // 0..65535 over the display the pen is mapped to
    USHORT Y;
    USHORT Pressure; // 0..8191
    SHORT  TiltX;    // hundredths of a degree
    SHORT  TiltY;
} PEN_REPORT;
#pragma pack(pop)

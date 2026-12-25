// What TopVNC and its microphone driver agree on.
// `src/virtual_microphone.rs` holds the same values.
#pragma once

// The device interface that TopVNC looks for, which is also the property set.
// {15B6A9D4-3C0E-4B57-9A41-7E2D5C81F06B}
DEFINE_GUID(GUID_TOPVNC_MICROPHONE,
    0x15b6a9d4, 0x3c0e, 0x4b57, 0x9a, 0x41, 0x7e, 0x2d, 0x5c, 0x81, 0xf0, 0x6b);

// Get: a ULONG, TOPVNC_MICROPHONE_VERSION.
#define TOPVNC_PROPERTY_VERSION 0
// Set: 1 to TOPVNC_MAX_WRITE_FRAMES samples, 16-bit mono at 48 kHz.
#define TOPVNC_PROPERTY_SAMPLES 1

#define TOPVNC_MICROPHONE_VERSION 1
#define TOPVNC_MAX_WRITE_FRAMES 960

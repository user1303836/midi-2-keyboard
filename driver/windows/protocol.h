// The contract between the MIDI 2 Keyboard virtual HID driver (this directory) and its one
// client, the application (crates/m2k-output/src/windows/driver.rs). Change both together and
// raise M2K_PROTOCOL_VERSION when a client built for the old form would misbehave.
//
// The driver is a root-enumerated UMDF 2 HID minidriver. To Windows it is one HID device with
// five top-level collections: a keyboard, a consumer control (media keys), a system control
// (power, sleep, wake), a mouse, and a vendor-defined collection. Windows opens the first four
// itself; the application opens the vendor collection and writes output reports to it, and the
// driver hands each one on as an input report of the collection it names. What Windows and
// every program then see is input from a HID device, not injected input.
//
// Finding the device: enumerate the HID device interfaces, keep the one whose attributes are
// M2K_VENDOR_ID / M2K_PRODUCT_ID and whose top-level usage is M2K_USAGE_PAGE / M2K_USAGE.
//
// INPUT REPORTS (what Windows receives; the first byte is the report id)
//
//   M2K_REPORT_KEYBOARD   [id][modifiers][key 0] .. [key 31]                        34 bytes
//       modifiers: bit 0 LeftCtrl, 1 LeftShift, 2 LeftAlt, 3 LeftGui, 4 RightCtrl,
//       5 RightShift, 6 RightAlt, 7 RightGui (usages 0xE0..0xE7 of the keyboard page).
//       keys: the usages (keyboard page 0x07) of every other key that is down, in any order,
//       0 = empty slot. The report is the whole state: a key missing from it is up.
//   M2K_REPORT_CONSUMER   [id][usage 0 lo][usage 0 hi] .. [usage 3 lo][usage 3 hi]   9 bytes
//       consumer page (0x0C) usages that are down, 0 = empty slot. Whole state.
//   M2K_REPORT_SYSTEM     [id][bits]                                                 2 bytes
//       bit 0 System Power Down (0x81), 1 System Sleep (0x82), 2 System Wake Up (0x83) of
//       the generic desktop page. Whole state.
//   M2K_REPORT_MOUSE      [id][buttons][dx lo][dx hi][dy lo][dy hi][wheel][pan]      8 bytes
//       buttons: bit 0 left, 1 right, 2 middle, 3 back, 4 forward (whole state).
//       dx, dy: relative movement, signed 16 bit, positive = right / down.
//       wheel: signed 8 bit notches, positive = away from the user. pan: horizontal notches,
//       positive = right. Movement and wheel are events: they are not remembered.
//
// OUTPUT REPORT (what the application writes to the vendor collection)
//
//   [M2K_REPORT_COMMAND][payload: M2K_COMMAND_PAYLOAD bytes, zero padded]           41 bytes
//
//   The payload's first byte says what it is:
//     1..4                 an input report exactly as above (its id first); passed on in order.
//     M2K_COMMAND_KEEPALIVE  nothing to pass on; only feeds the watchdog.
//     M2K_COMMAND_RELEASE    everything up: the driver sends empty keyboard, consumer, system
//                            and mouse-button reports for whatever it has seen down.
//   Anything else is refused (the write fails with an invalid-parameter error).
//
// FEATURE REPORT (read from the vendor collection)
//
//   [M2K_REPORT_INFO][M2K_PROTOCOL_VERSION][reserved, 0]                             3 bytes
//
// THE WATCHDOG. The driver cannot see its client's handle close, so it cannot tell a crashed
// application from a quiet one. While any key or button is down in the state the driver has
// passed on, it expects a write (any command) at least every M2K_WATCHDOG_MS; when none
// arrives it does what M2K_COMMAND_RELEASE does. A client that holds something down must
// therefore send M2K_COMMAND_KEEPALIVE a few times within that window (every
// M2K_KEEPALIVE_MS), and must send its whole state again after a pause that long (it may have
// been released under it).

#pragma once

#define M2K_PROTOCOL_VERSION 1

// The device's identity. These are not USB ids (the device is not on a bus); they only have
// to tell this device from every other HID device on the machine.
#define M2K_VENDOR_ID 0x4D32
#define M2K_PRODUCT_ID 0x4B42
#define M2K_DEVICE_VERSION 0x0100

// The hardware id the driver package installs on (root enumerated).
#define M2K_HARDWARE_ID L"Root\\M2KVirtualHid"

// The vendor-defined top-level collection the application opens.
#define M2K_USAGE_PAGE 0xFF4D
#define M2K_USAGE 0x0001

#define M2K_REPORT_KEYBOARD 0x01
#define M2K_REPORT_CONSUMER 0x02
#define M2K_REPORT_SYSTEM 0x03
#define M2K_REPORT_MOUSE 0x04
#define M2K_REPORT_COMMAND 0x40
#define M2K_REPORT_INFO 0x41

#define M2K_KEYBOARD_KEYS 32
#define M2K_CONSUMER_KEYS 4

// Report sizes in bytes, report id included.
#define M2K_KEYBOARD_REPORT_SIZE (2 + M2K_KEYBOARD_KEYS)
#define M2K_CONSUMER_REPORT_SIZE (1 + 2 * M2K_CONSUMER_KEYS)
#define M2K_SYSTEM_REPORT_SIZE 2
#define M2K_MOUSE_REPORT_SIZE 8
#define M2K_COMMAND_PAYLOAD 40
#define M2K_COMMAND_REPORT_SIZE (1 + M2K_COMMAND_PAYLOAD)
#define M2K_INFO_REPORT_SIZE 3

#define M2K_COMMAND_KEEPALIVE 0xF0
#define M2K_COMMAND_RELEASE 0xF1

#define M2K_WATCHDOG_MS 2000
#define M2K_KEEPALIVE_MS 500

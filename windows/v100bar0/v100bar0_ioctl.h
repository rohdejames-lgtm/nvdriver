/*
 * v100bar0 wire protocol, shared by the kernel helper and v100-unlock.exe.
 * Must match windows/v100-unlock/src/winbar0.rs exactly.
 *
 * Every request starts with the protocol version. All fields are 32-bit
 * little-endian. Transfer type is METHOD_BUFFERED; access is limited to
 * elevated Administrators by the helper's IRP_MJ_CREATE check.
 */
#pragma once

#define V100BAR0_PROTOCOL_VERSION 2u
#define V100BAR0_MAX_CARDS 8u

#define V100BAR0_DEVICE_NAME L"\\Device\\V100Bar0"
#define V100BAR0_DOS_NAME L"\\DosDevices\\V100Bar0"

/* CTL_CODE(FILE_DEVICE_UNKNOWN, fn, METHOD_BUFFERED, FILE_ANY_ACCESS) */
#define V100BAR0_CTL(fn) ((0x22u << 16) | ((fn) << 2))
#define IOCTL_V100BAR0_ADD V100BAR0_CTL(0x900u)
#define IOCTL_V100BAR0_LIST V100BAR0_CTL(0x901u)
#define IOCTL_V100BAR0_READ32 V100BAR0_CTL(0x902u)
#define IOCTL_V100BAR0_WRITE32 V100BAR0_CTL(0x903u)

/* ADD: register a card. The helper maps BAR0 only after it proves the
 * address is a Tesla V100's BAR0 (not RAM, chip ID, and the GPU's own
 * copy of its PCI config space naming this vendor/device and this BAR). */
typedef struct V100BAR0_ADD_REQUEST {
    unsigned int version;
    unsigned int bus;
    unsigned int device;
    unsigned int function;
    unsigned int bar0_low;
    unsigned int bar0_high;
} V100BAR0_ADD_REQUEST;

typedef struct V100BAR0_ADD_REPLY {
    unsigned int version;
    unsigned int index;
} V100BAR0_ADD_REPLY;

typedef struct V100BAR0_CARD_ENTRY {
    unsigned int bus;
    unsigned int device;
    unsigned int function;
    unsigned int device_id;
} V100BAR0_CARD_ENTRY;

/* LIST: input is just the version word. */
typedef struct V100BAR0_LIST_REPLY {
    unsigned int version;
    unsigned int count;
    V100BAR0_CARD_ENTRY cards[V100BAR0_MAX_CARDS];
} V100BAR0_LIST_REPLY;

typedef struct V100BAR0_READ_REQUEST {
    unsigned int version;
    unsigned int index;
    unsigned int offset;
} V100BAR0_READ_REQUEST;
/* READ32 reply: one unsigned int. */

typedef struct V100BAR0_WRITE_REQUEST {
    unsigned int version;
    unsigned int index;
    unsigned int offset;
    unsigned int value;
} V100BAR0_WRITE_REQUEST;
/* WRITE32 reply: none. */

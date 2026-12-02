/*
 * v100bar0.sys: a minimal Windows kernel helper that lets v100-unlock.exe
 * change a Tesla V100's HBM2 memory clock, the way the Linux tool does through
 * /sys/bus/pci/devices/<bdf>/resource0.
 *
 * It is not a GPU driver. NVIDIA's driver keeps owning and running the card.
 * This helper maps the card's BAR0 register window a second time and answers
 * single 32-bit register reads and writes, under these rules:
 *
 *   - Only elevated Administrators can open it (IRP_MJ_CREATE checks the
 *     caller's token with SeTokenIsAdmin). One handle at a time.
 *   - A card is mapped only after the helper proves the address is a Tesla
 *     V100's BAR0: 16 MiB aligned, not system RAM, PMC_BOOT_0 reads as a
 *     GV100, and the GPU's own copy of its PCI config space (BAR0+0x88000)
 *     names NVIDIA, a V100 device ID, and this exact BAR0 address.
 *   - Reads must be aligned, inside BAR0, and outside the write-only HBM PLL
 *     multicast window 0x988000..0x98C000 (reading it hangs the PRI ring).
 *   - The only register that can be written is HBMPLL_COEFF_MC (0x98BC98),
 *     and only with the card's current coefficient with a new NDIV in 60..82
 *     (810..1107 MHz) at stock dividers (MDIV 2, PLDIV 1). Nothing else, ever.
 *
 * Register facts come from FBR-RAM-Downloader v100-unlock (MIT) and nvdriver
 * src/nvidia/src/gpu/hbm_clock.rs and registers.rs (PCFG_BASE = 0x88000).
 */
#include <ntifs.h>
#include "v100bar0_ioctl.h"

#define BAR0_SIZE (16u << 20)
#define PMC_BOOT_0 0x000000u
#define BOOT0_GV100 0x140000A1u
#define PCFG_BASE 0x088000u
#define PCFG_ID (PCFG_BASE + 0x00u)
#define PCFG_BAR0 (PCFG_BASE + 0x10u)
#define PCFG_BAR0_HIGH (PCFG_BASE + 0x14u)
#define HBMPLL_COEFF_MC 0x98BC98u
#define NO_READ_START 0x988000u
#define NO_READ_END 0x98C000u
#define FBPA0_COEFF 0x903C98u
#define NVIDIA_VENDOR 0x10DEu

#define STOCK_MDIV 2u
#define STOCK_PLDIV 1u
#define MIN_NDIV 60u /* V100-FHHL stock, 810 MHz */
#define MAX_NDIV 82u /* V100S factory spec, 1107 MHz */

DRIVER_INITIALIZE DriverEntry;
static DRIVER_UNLOAD V100Unload;
_Dispatch_type_(IRP_MJ_CREATE) static DRIVER_DISPATCH V100Create;
_Dispatch_type_(IRP_MJ_CLOSE) static DRIVER_DISPATCH V100Close;
_Dispatch_type_(IRP_MJ_DEVICE_CONTROL) static DRIVER_DISPATCH V100Control;

typedef struct V100_CARD {
    ULONGLONG pa;
    PUCHAR va;
    ULONG bus;
    ULONG device;
    ULONG function;
    ULONG device_id;
} V100_CARD;

static V100_CARD g_cards[V100BAR0_MAX_CARDS];
static ULONG g_count;
static FAST_MUTEX g_lock;

/* The Tesla V100 PCI device IDs v100-unlock knows (card.rs V100_MODELS). */
static const USHORT k_v100_ids[] = {
    0x1db0, 0x1db1, 0x1db2, 0x1db3, 0x1db4, 0x1db5, 0x1db6,
    0x1db7, 0x1db8, 0x1dbd, 0x1df0, 0x1df2, 0x1df5, 0x1df6,
};

static BOOLEAN IsV100(ULONG device_id)
{
    ULONG i;
    for (i = 0; i < RTL_NUMBER_OF(k_v100_ids); i++) {
        if (k_v100_ids[i] == device_id) {
            return TRUE;
        }
    }
    return FALSE;
}

static BOOLEAN IsBusError(ULONG value)
{
    return value == 0xFFFFFFFFu || (value & 0xFFF00000u) == 0xBAD00000u;
}

static ULONG Rd(const V100_CARD *card, ULONG off)
{
    return READ_REGISTER_ULONG((volatile ULONG *)(card->va + off));
}

static ULONG RdVa(PUCHAR va, ULONG off)
{
    return READ_REGISTER_ULONG((volatile ULONG *)(va + off));
}

/* TRUE if [pa, pa+len) overlaps any range the memory manager owns as RAM.
 * Mapping RAM uncached would alias it with a cached mapping. */
static BOOLEAN OverlapsRam(ULONGLONG pa, ULONGLONG len)
{
    PPHYSICAL_MEMORY_RANGE ranges = MmGetPhysicalMemoryRanges();
    PPHYSICAL_MEMORY_RANGE r;
    BOOLEAN overlap = FALSE;
    if (ranges == NULL) {
        return TRUE; /* cannot prove it is not RAM: refuse */
    }
    for (r = ranges; r->BaseAddress.QuadPart != 0 || r->NumberOfBytes.QuadPart != 0; r++) {
        ULONGLONG base = (ULONGLONG)r->BaseAddress.QuadPart;
        ULONGLONG end = base + (ULONGLONG)r->NumberOfBytes.QuadPart;
        if (pa < end && base < pa + len) {
            overlap = TRUE;
            break;
        }
    }
    ExFreePool(ranges);
    return overlap;
}

static NTSTATUS AddCard(const V100BAR0_ADD_REQUEST *req, unsigned int *index)
{
    ULONGLONG pa = ((ULONGLONG)req->bar0_high << 32) | req->bar0_low;
    PHYSICAL_ADDRESS phys;
    PUCHAR va;
    ULONG boot0, id, bar, bar_high, i;
    BOOLEAN bar64;
    NTSTATUS status = STATUS_SUCCESS;

    if (pa == 0 || (pa & (BAR0_SIZE - 1)) != 0 || req->bus > 255 || req->device > 31 ||
        req->function > 7) {
        return STATUS_INVALID_PARAMETER;
    }

    ExAcquireFastMutex(&g_lock);
    for (i = 0; i < g_count; i++) {
        if (g_cards[i].pa == pa) {
            *index = i;
            goto out;
        }
    }
    if (g_count >= V100BAR0_MAX_CARDS) {
        status = STATUS_INSUFFICIENT_RESOURCES;
        goto out;
    }
    if (OverlapsRam(pa, BAR0_SIZE)) {
        status = STATUS_CONFLICTING_ADDRESSES;
        goto out;
    }
    phys.QuadPart = (LONGLONG)pa;
    va = (PUCHAR)MmMapIoSpaceEx(phys, BAR0_SIZE, PAGE_READWRITE | PAGE_NOCACHE);
    if (va == NULL) {
        status = STATUS_INSUFFICIENT_RESOURCES;
        goto out;
    }
    /* Chip ID first: nothing else is read unless this is a GV100. */
    boot0 = RdVa(va, PMC_BOOT_0);
    if (boot0 != BOOT0_GV100) {
        MmUnmapIoSpace(va, BAR0_SIZE);
        status = STATUS_DEVICE_CONFIGURATION_ERROR;
        goto out;
    }
    id = RdVa(va, PCFG_ID);
    bar = RdVa(va, PCFG_BAR0);
    bar64 = ((bar >> 1) & 3u) == 2u;
    bar_high = bar64 ? RdVa(va, PCFG_BAR0_HIGH) : 0;
    if ((id & 0xFFFFu) != NVIDIA_VENDOR || !IsV100(id >> 16) || (bar & 1u) != 0 ||
        (bar & ~0xFu) != req->bar0_low || bar_high != req->bar0_high) {
        MmUnmapIoSpace(va, BAR0_SIZE);
        status = STATUS_DEVICE_CONFIGURATION_ERROR;
        goto out;
    }
    g_cards[g_count].pa = pa;
    g_cards[g_count].va = va;
    g_cards[g_count].bus = req->bus;
    g_cards[g_count].device = req->device;
    g_cards[g_count].function = req->function;
    g_cards[g_count].device_id = id >> 16;
    *index = g_count;
    g_count++;
out:
    ExReleaseFastMutex(&g_lock);
    return status;
}

/* Caller holds g_lock. */
static NTSTATUS ReadReg(const V100BAR0_READ_REQUEST *req, ULONG *value)
{
    if (req->index >= g_count) {
        return STATUS_INVALID_PARAMETER;
    }
    if ((req->offset & 3u) != 0 || req->offset >= BAR0_SIZE ||
        (req->offset >= NO_READ_START && req->offset < NO_READ_END)) {
        return STATUS_ACCESS_DENIED;
    }
    *value = Rd(&g_cards[req->index], req->offset);
    return STATUS_SUCCESS;
}

/* Caller holds g_lock. */
static NTSTATUS WriteReg(const V100BAR0_WRITE_REQUEST *req)
{
    const V100_CARD *card;
    ULONG current, value = req->value;
    ULONG mdiv = value & 0xFFu, ndiv = (value >> 8) & 0xFFu, pldiv = (value >> 16) & 0x3Fu;

    if (req->index >= g_count) {
        return STATUS_INVALID_PARAMETER;
    }
    if (req->offset != HBMPLL_COEFF_MC) {
        return STATUS_ACCESS_DENIED;
    }
    card = &g_cards[req->index];
    if (Rd(card, PMC_BOOT_0) != BOOT0_GV100) {
        return STATUS_DEVICE_NOT_READY; /* never write into a hung register bus */
    }
    current = Rd(card, FBPA0_COEFF);
    if (IsBusError(current)) {
        return STATUS_DEVICE_NOT_READY;
    }
    /* Only NDIV may differ from what the card runs now. */
    if ((value & ~0xFF00u) != (current & ~0xFF00u) || mdiv != STOCK_MDIV ||
        pldiv != STOCK_PLDIV || ndiv < MIN_NDIV || ndiv > MAX_NDIV) {
        return STATUS_ACCESS_DENIED;
    }
    WRITE_REGISTER_ULONG((volatile ULONG *)(card->va + HBMPLL_COEFF_MC), value);
    return STATUS_SUCCESS;
}

static NTSTATUS V100Control(PDEVICE_OBJECT device, PIRP irp)
{
    PIO_STACK_LOCATION sp = IoGetCurrentIrpStackLocation(irp);
    ULONG code = sp->Parameters.DeviceIoControl.IoControlCode;
    ULONG in_len = sp->Parameters.DeviceIoControl.InputBufferLength;
    ULONG out_len = sp->Parameters.DeviceIoControl.OutputBufferLength;
    PVOID buffer = irp->AssociatedIrp.SystemBuffer;
    ULONG_PTR info = 0;
    NTSTATUS status = STATUS_INVALID_DEVICE_REQUEST;
    UNREFERENCED_PARAMETER(device);

    if (buffer == NULL || in_len < sizeof(ULONG) || *(const ULONG *)buffer != V100BAR0_PROTOCOL_VERSION) {
        status = STATUS_REVISION_MISMATCH;
        goto done;
    }
    switch (code) {
    case IOCTL_V100BAR0_ADD: {
        V100BAR0_ADD_REQUEST req;
        V100BAR0_ADD_REPLY reply;
        if (in_len < sizeof(req) || out_len < sizeof(reply)) {
            status = STATUS_BUFFER_TOO_SMALL;
            break;
        }
        RtlCopyMemory(&req, buffer, sizeof(req));
        reply.version = V100BAR0_PROTOCOL_VERSION;
        reply.index = 0;
        status = AddCard(&req, &reply.index);
        if (NT_SUCCESS(status)) {
            RtlCopyMemory(buffer, &reply, sizeof(reply));
            info = sizeof(reply);
        }
        break;
    }
    case IOCTL_V100BAR0_LIST: {
        V100BAR0_LIST_REPLY reply;
        ULONG i;
        if (out_len < sizeof(reply)) {
            status = STATUS_BUFFER_TOO_SMALL;
            break;
        }
        RtlZeroMemory(&reply, sizeof(reply));
        reply.version = V100BAR0_PROTOCOL_VERSION;
        ExAcquireFastMutex(&g_lock);
        reply.count = g_count;
        for (i = 0; i < g_count; i++) {
            reply.cards[i].bus = g_cards[i].bus;
            reply.cards[i].device = g_cards[i].device;
            reply.cards[i].function = g_cards[i].function;
            reply.cards[i].device_id = g_cards[i].device_id;
        }
        ExReleaseFastMutex(&g_lock);
        RtlCopyMemory(buffer, &reply, sizeof(reply));
        info = sizeof(reply);
        status = STATUS_SUCCESS;
        break;
    }
    case IOCTL_V100BAR0_READ32: {
        V100BAR0_READ_REQUEST req;
        ULONG value = 0;
        if (in_len < sizeof(req) || out_len < sizeof(ULONG)) {
            status = STATUS_BUFFER_TOO_SMALL;
            break;
        }
        RtlCopyMemory(&req, buffer, sizeof(req));
        ExAcquireFastMutex(&g_lock);
        status = ReadReg(&req, &value);
        ExReleaseFastMutex(&g_lock);
        if (NT_SUCCESS(status)) {
            RtlCopyMemory(buffer, &value, sizeof(value));
            info = sizeof(value);
        }
        break;
    }
    case IOCTL_V100BAR0_WRITE32: {
        V100BAR0_WRITE_REQUEST req;
        if (in_len < sizeof(req)) {
            status = STATUS_BUFFER_TOO_SMALL;
            break;
        }
        RtlCopyMemory(&req, buffer, sizeof(req));
        ExAcquireFastMutex(&g_lock);
        status = WriteReg(&req);
        ExReleaseFastMutex(&g_lock);
        break;
    }
    default:
        status = STATUS_INVALID_DEVICE_REQUEST;
        break;
    }
done:
    irp->IoStatus.Status = status;
    irp->IoStatus.Information = info;
    IoCompleteRequest(irp, IO_NO_INCREMENT);
    return status;
}

static NTSTATUS V100Create(PDEVICE_OBJECT device, PIRP irp)
{
    PIO_STACK_LOCATION sp = IoGetCurrentIrpStackLocation(irp);
    PIO_SECURITY_CONTEXT sc = sp->Parameters.Create.SecurityContext;
    NTSTATUS status = STATUS_ACCESS_DENIED;
    UNREFERENCED_PARAMETER(device);

    if (sc != NULL && sc->AccessState != NULL) {
        PSECURITY_SUBJECT_CONTEXT subject = &sc->AccessState->SubjectSecurityContext;
        PACCESS_TOKEN token;
        SeLockSubjectContext(subject);
        token = SeQuerySubjectContextToken(subject);
        if (token != NULL && SeTokenIsAdmin(token)) {
            status = STATUS_SUCCESS;
        }
        SeUnlockSubjectContext(subject);
    }
    irp->IoStatus.Status = status;
    irp->IoStatus.Information = 0;
    IoCompleteRequest(irp, IO_NO_INCREMENT);
    return status;
}

static NTSTATUS V100Close(PDEVICE_OBJECT device, PIRP irp)
{
    UNREFERENCED_PARAMETER(device);
    irp->IoStatus.Status = STATUS_SUCCESS;
    irp->IoStatus.Information = 0;
    IoCompleteRequest(irp, IO_NO_INCREMENT);
    return STATUS_SUCCESS;
}

static void V100Unload(PDRIVER_OBJECT driver)
{
    UNICODE_STRING dos;
    ULONG i;
    RtlInitUnicodeString(&dos, V100BAR0_DOS_NAME);
    IoDeleteSymbolicLink(&dos);
    for (i = 0; i < g_count; i++) {
        MmUnmapIoSpace(g_cards[i].va, BAR0_SIZE);
        g_cards[i].va = NULL;
    }
    g_count = 0;
    if (driver->DeviceObject != NULL) {
        IoDeleteDevice(driver->DeviceObject);
    }
}

NTSTATUS DriverEntry(PDRIVER_OBJECT driver, PUNICODE_STRING registry_path)
{
    UNICODE_STRING name, dos;
    PDEVICE_OBJECT device = NULL;
    NTSTATUS status;
    UNREFERENCED_PARAMETER(registry_path);

    ExInitializeFastMutex(&g_lock);
    g_count = 0;
    RtlInitUnicodeString(&name, V100BAR0_DEVICE_NAME);
    RtlInitUnicodeString(&dos, V100BAR0_DOS_NAME);
    status = IoCreateDevice(driver, 0, &name, FILE_DEVICE_UNKNOWN, FILE_DEVICE_SECURE_OPEN,
                            TRUE /* one handle at a time */, &device);
    if (!NT_SUCCESS(status)) {
        return status;
    }
    status = IoCreateSymbolicLink(&dos, &name);
    if (!NT_SUCCESS(status)) {
        IoDeleteDevice(device);
        return status;
    }
    driver->MajorFunction[IRP_MJ_CREATE] = V100Create;
    driver->MajorFunction[IRP_MJ_CLOSE] = V100Close;
    driver->MajorFunction[IRP_MJ_DEVICE_CONTROL] = V100Control;
    driver->DriverUnload = V100Unload;
    device->Flags &= ~DO_DEVICE_INITIALIZING;
    return STATUS_SUCCESS;
}

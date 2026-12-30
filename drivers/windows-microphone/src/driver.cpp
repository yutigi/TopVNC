// TopVNC Microphone: a microphone whose sound comes from TopVNC.
//
// One WaveRT capture endpoint, 16-bit mono at 48 kHz; Windows converts for
// apps. TopVNC writes samples with a property on the topology filter (see
// interface.h). A timer moves them into the buffer of the app that records, as
// a sound card would.
//
// Derived in part from Microsoft's Simple Audio Sample,
// Copyright (c) Microsoft Corporation, under the MS-PL (LICENSE-MS-PL.txt).
//
// Everything stays in non-paged memory: the code is small, and most of it runs
// at DISPATCH_LEVEL.

#include <initguid.h>
#include <portcls.h>
#include <stdunk.h>
#include <ksdebug.h>

#include "capture_clock.h"
#include "interface.h"
#include "sample_ring.h"

static const ULONG PoolTag = 'cVnT';
static const ULONG SampleBytes = sizeof(SHORT);
static const ULONG Channels = 1;
static const ULONG MaxBufferFrames = 2 * 48000;
static const ULONG MaxNotifications = 2;
static const ULONG MaxEvents = 8;
static const LONGLONG Millisecond = 10000;

// Method declarations take their annotations from the portcls.h macros.
#pragma warning(disable : 28251)

// Zeroed and not executable. `noexcept` makes the compiler check for null
// before it runs a constructor.
void* operator new(size_t size, ULONG tag) noexcept
{
    return ExAllocatePool2(POOL_FLAG_NON_PAGED, size, tag);
}

// stdunk.lib has the one without a size.
void __cdecl operator delete(void* memory, size_t)
{
    if (memory != nullptr)
    {
        ExFreePoolWithTag(memory, PoolTag);
    }
}

//=============================================================================
// The samples TopVNC wrote. There is one microphone, whichever devices exist.
//=============================================================================
static SampleRing g_ring;
static KSPIN_LOCK g_ringLock;

static void ResetRing()
{
    KIRQL irql;
    KeAcquireSpinLock(&g_ringLock, &irql);
    g_ring.Reset();
    KeReleaseSpinLock(&g_ringLock, irql);
}

//=============================================================================
// Stream: an app that records
//=============================================================================
class MicrophoneStream : public IMiniportWaveRTStreamNotification, public CUnknown
{
public:
    DECLARE_STD_UNKNOWN();
    explicit MicrophoneStream(PPORTWAVERTSTREAM port);
    ~MicrophoneStream();
    NTSTATUS Init();

    IMP_IMiniportWaveRTStream;
    IMP_IMiniportWaveRTStreamNotification;

private:
    static EXT_CALLBACK Tick;
    void Advance();
    NTSTATUS Allocate(ULONG notifications, ULONG requested, PMDL* mdl, ULONG* actual,
        ULONG* offset, MEMORY_CACHING_TYPE* cache);
    void Free(PMDL mdl);

    // Not referenced: it owns this stream.
    PPORTWAVERTSTREAM m_port;
    PEX_TIMER m_timer;

    // Everything below is guarded by m_lock.
    KSPIN_LOCK m_lock;
    KSSTATE m_state;
    CaptureClock m_clock;
    SHORT* m_buffer;
    ULONG m_bufferFrames;
    // Frames between notifications, or 0 for none.
    ULONG m_periodFrames;
    PKEVENT m_events[MaxEvents];
};

MicrophoneStream::MicrophoneStream(PPORTWAVERTSTREAM port)
    : CUnknown(nullptr), m_port(port), m_timer(nullptr), m_state(KSSTATE_STOP),
      m_buffer(nullptr), m_bufferFrames(0), m_periodFrames(0)
{
    KeInitializeSpinLock(&m_lock);
    RtlZeroMemory(m_events, sizeof(m_events));
    m_clock.Reset();
}

MicrophoneStream::~MicrophoneStream()
{
    if (m_timer != nullptr)
    {
        // Cancel it, and wait for a tick that is already running.
        ExDeleteTimer(m_timer, TRUE, TRUE, nullptr);
    }
}

NTSTATUS MicrophoneStream::Init()
{
    m_timer = ExAllocateTimer(Tick, this, EX_TIMER_HIGH_RESOLUTION);
    return m_timer != nullptr ? STATUS_SUCCESS : STATUS_INSUFFICIENT_RESOURCES;
}

STDMETHODIMP_(NTSTATUS) MicrophoneStream::NonDelegatingQueryInterface(REFIID iid, PVOID* object)
{
    if (IsEqualGUIDAligned(iid, IID_IUnknown))
    {
        *object = PVOID(PUNKNOWN(PMINIPORTWAVERTSTREAMNOTIFICATION(this)));
    }
    else if (IsEqualGUIDAligned(iid, IID_IMiniportWaveRTStream))
    {
        *object = PVOID(PMINIPORTWAVERTSTREAM(this));
    }
    else if (IsEqualGUIDAligned(iid, IID_IMiniportWaveRTStreamNotification))
    {
        *object = PVOID(PMINIPORTWAVERTSTREAMNOTIFICATION(this));
    }
    else
    {
        *object = nullptr;
        return STATUS_INVALID_PARAMETER;
    }
    PUNKNOWN(*object)->AddRef();
    return STATUS_SUCCESS;
}

// Records up to now, and tells the app when a period is full.
// Called with m_lock held.
void MicrophoneStream::Advance()
{
    if (m_state != KSSTATE_RUN || m_buffer == nullptr)
    {
        return;
    }
    const ULONGLONG before = m_clock.Done();
    ULONG due = m_clock.Advance(KeQueryPerformanceCounter(nullptr).QuadPart, m_bufferFrames);
    KeAcquireSpinLockAtDpcLevel(&g_ringLock);
    while (due > 0)
    {
        const ULONG at = static_cast<ULONG>(m_clock.Done() % m_bufferFrames);
        const ULONG run = min(due, m_bufferFrames - at);
        g_ring.Read(m_buffer + at, run);
        m_clock.Complete(run);
        due -= run;
    }
    KeReleaseSpinLockFromDpcLevel(&g_ringLock);
    if (m_periodFrames != 0 && before / m_periodFrames != m_clock.Done() / m_periodFrames)
    {
        for (PKEVENT event : m_events)
        {
            if (event != nullptr)
            {
                KeSetEvent(event, IO_NO_INCREMENT, FALSE);
            }
        }
    }
}

_Function_class_(EXT_CALLBACK)
_IRQL_requires_(DISPATCH_LEVEL)
_IRQL_requires_same_
void MicrophoneStream::Tick(PEX_TIMER, PVOID context)
{
    MicrophoneStream* stream = static_cast<MicrophoneStream*>(context);
    if (stream == nullptr)
    {
        return;
    }
    KeAcquireSpinLockAtDpcLevel(&stream->m_lock);
    stream->Advance();
    KeReleaseSpinLockFromDpcLevel(&stream->m_lock);
}

STDMETHODIMP_(NTSTATUS) MicrophoneStream::SetState(KSSTATE state)
{
    if (state == KSSTATE_RUN)
    {
        // What was said before the app listened is not for it.
        ResetRing();
    }
    KIRQL irql;
    KeAcquireSpinLock(&m_lock, &irql);
    const KSSTATE before = m_state;
    if (state == KSSTATE_RUN && before != KSSTATE_RUN)
    {
        LARGE_INTEGER frequency;
        const LARGE_INTEGER now = KeQueryPerformanceCounter(&frequency);
        m_clock.Start(now.QuadPart, frequency.QuadPart);
    }
    else if (state != KSSTATE_RUN)
    {
        Advance();
    }
    if (state == KSSTATE_STOP)
    {
        m_clock.Reset();
    }
    m_state = state;
    KeReleaseSpinLock(&m_lock, irql);

    if (state == KSSTATE_RUN && before != KSSTATE_RUN)
    {
        ExSetTimer(m_timer, -Millisecond, Millisecond, nullptr);
    }
    else if (state != KSSTATE_RUN && before == KSSTATE_RUN)
    {
        // A tick that still runs finds the new state and does nothing.
        ExCancelTimer(m_timer, nullptr);
    }
    return STATUS_SUCCESS;
}

STDMETHODIMP_(NTSTATUS) MicrophoneStream::GetPosition(PKSAUDIO_POSITION position)
{
    KIRQL irql;
    KeAcquireSpinLock(&m_lock, &irql);
    Advance();
    const ULONGLONG offset =
        m_bufferFrames != 0 ? m_clock.Done() % m_bufferFrames * SampleBytes : 0;
    KeReleaseSpinLock(&m_lock, irql);
    position->PlayOffset = offset;
    position->WriteOffset = offset;
    return STATUS_SUCCESS;
}

NTSTATUS MicrophoneStream::Allocate(ULONG notifications, ULONG requested, PMDL* mdl,
    ULONG* actual, ULONG* offset, MEMORY_CACHING_TYPE* cache)
{
    // Periods are whole samples, and the buffer is whole periods.
    const ULONG parts = max(notifications, 1ul);
    ULONG frames = min(requested / SampleBytes, MaxBufferFrames);
    frames -= frames % parts;
    if (frames == 0 || m_buffer != nullptr)
    {
        return STATUS_INVALID_PARAMETER;
    }
    PHYSICAL_ADDRESS highest;
    highest.QuadPart = MAXULONG;
    PMDL pages = m_port->AllocatePagesForMdl(highest, frames * SampleBytes);
    if (pages == nullptr)
    {
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    // Fewer pages than asked for may come back.
    SHORT* buffer = MmGetMdlByteCount(pages) >= frames * SampleBytes
        ? static_cast<SHORT*>(m_port->MapAllocatedPages(pages, MmCached))
        : nullptr;
    if (buffer == nullptr)
    {
        m_port->FreePagesFromMdl(pages);
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    RtlZeroMemory(buffer, frames * SampleBytes);

    KIRQL irql;
    KeAcquireSpinLock(&m_lock, &irql);
    m_buffer = buffer;
    m_bufferFrames = frames;
    m_periodFrames = notifications != 0 ? frames / notifications : 0;
    KeReleaseSpinLock(&m_lock, irql);

    *mdl = pages;
    *actual = frames * SampleBytes;
    *offset = 0;
    *cache = MmCached;
    return STATUS_SUCCESS;
}

void MicrophoneStream::Free(PMDL mdl)
{
    KIRQL irql;
    KeAcquireSpinLock(&m_lock, &irql);
    SHORT* buffer = m_buffer;
    m_buffer = nullptr;
    m_bufferFrames = 0;
    m_periodFrames = 0;
    KeReleaseSpinLock(&m_lock, irql);
    if (mdl != nullptr)
    {
        if (buffer != nullptr)
        {
            m_port->UnmapAllocatedPages(buffer, mdl);
        }
        m_port->FreePagesFromMdl(mdl);
    }
}

STDMETHODIMP_(NTSTATUS) MicrophoneStream::AllocateAudioBuffer(ULONG requested, PMDL* mdl,
    ULONG* actual, ULONG* offset, MEMORY_CACHING_TYPE* cache)
{
    return Allocate(0, requested, mdl, actual, offset, cache);
}

STDMETHODIMP_(VOID) MicrophoneStream::FreeAudioBuffer(PMDL mdl, ULONG)
{
    Free(mdl);
}

STDMETHODIMP_(NTSTATUS) MicrophoneStream::AllocateBufferWithNotification(ULONG notifications,
    ULONG requested, PMDL* mdl, ULONG* actual, ULONG* offset, MEMORY_CACHING_TYPE* cache)
{
    if (notifications == 0 || notifications > MaxNotifications)
    {
        return STATUS_INVALID_PARAMETER;
    }
    return Allocate(notifications, requested, mdl, actual, offset, cache);
}

STDMETHODIMP_(VOID) MicrophoneStream::FreeBufferWithNotification(PMDL mdl, ULONG)
{
    Free(mdl);
}

STDMETHODIMP_(NTSTATUS) MicrophoneStream::RegisterNotificationEvent(PKEVENT event)
{
    NTSTATUS status = STATUS_INSUFFICIENT_RESOURCES;
    KIRQL irql;
    KeAcquireSpinLock(&m_lock, &irql);
    PKEVENT* empty = nullptr;
    for (PKEVENT& slot : m_events)
    {
        if (slot == event)
        {
            empty = nullptr;
            status = STATUS_UNSUCCESSFUL;
            break;
        }
        if (slot == nullptr && empty == nullptr)
        {
            empty = &slot;
        }
    }
    if (empty != nullptr)
    {
        *empty = event;
        status = STATUS_SUCCESS;
    }
    KeReleaseSpinLock(&m_lock, irql);
    return status;
}

STDMETHODIMP_(NTSTATUS) MicrophoneStream::UnregisterNotificationEvent(PKEVENT event)
{
    NTSTATUS status = STATUS_NOT_FOUND;
    KIRQL irql;
    KeAcquireSpinLock(&m_lock, &irql);
    for (PKEVENT& slot : m_events)
    {
        if (slot == event)
        {
            slot = nullptr;
            status = STATUS_SUCCESS;
        }
    }
    KeReleaseSpinLock(&m_lock, irql);
    return status;
}

STDMETHODIMP_(NTSTATUS) MicrophoneStream::SetFormat(PKSDATAFORMAT)
{
    return STATUS_NOT_SUPPORTED;
}

STDMETHODIMP_(VOID) MicrophoneStream::GetHWLatency(KSRTAUDIO_HWLATENCY* latency)
{
    RtlZeroMemory(latency, sizeof(*latency));
}

STDMETHODIMP_(NTSTATUS) MicrophoneStream::GetPositionRegister(KSRTAUDIO_HWREGISTER*)
{
    return STATUS_NOT_IMPLEMENTED;
}

STDMETHODIMP_(NTSTATUS) MicrophoneStream::GetClockRegister(KSRTAUDIO_HWREGISTER*)
{
    return STATUS_NOT_IMPLEMENTED;
}

//=============================================================================
// Wave filter: where apps record from
//=============================================================================
enum { WavePinBridge, WavePinHost };
enum { TopologyPinMicrophone, TopologyPinBridge };

static KSDATARANGE_AUDIO HostRange = {
    { sizeof(KSDATARANGE_AUDIO), 0, 0, 0,
      STATICGUIDOF(KSDATAFORMAT_TYPE_AUDIO),
      STATICGUIDOF(KSDATAFORMAT_SUBTYPE_PCM),
      STATICGUIDOF(KSDATAFORMAT_SPECIFIER_WAVEFORMATEX) },
    Channels, 16, 16, 48000, 48000
};
static PKSDATARANGE HostRanges[] = { PKSDATARANGE(&HostRange) };

static KSDATARANGE BridgeRange = {
    sizeof(KSDATARANGE), 0, 0, 0,
    STATICGUIDOF(KSDATAFORMAT_TYPE_AUDIO),
    STATICGUIDOF(KSDATAFORMAT_SUBTYPE_ANALOG),
    STATICGUIDOF(KSDATAFORMAT_SPECIFIER_NONE)
};
static PKSDATARANGE BridgeRanges[] = { &BridgeRange };

static PCPIN_DESCRIPTOR WavePins[] = {
    // From the topology filter.
    { 0, 0, 0, nullptr,
      { 0, nullptr, 0, nullptr, SIZEOF_ARRAY(BridgeRanges), BridgeRanges,
        KSPIN_DATAFLOW_IN, KSPIN_COMMUNICATION_NONE, &KSCATEGORY_AUDIO, nullptr, 0 } },
    // To Windows, which shares the one stream between apps.
    { 1, 1, 0, nullptr,
      { 0, nullptr, 0, nullptr, SIZEOF_ARRAY(HostRanges), HostRanges,
        KSPIN_DATAFLOW_OUT, KSPIN_COMMUNICATION_SINK, &KSCATEGORY_AUDIO,
        &KSAUDFNAME_RECORDING_CONTROL, 0 } },
};
static PCNODE_DESCRIPTOR WaveNodes[] = { { 0, nullptr, &KSNODETYPE_ADC, nullptr } };
static PCCONNECTION_DESCRIPTOR WaveConnections[] = {
    { PCFILTER_NODE, WavePinBridge, 0, 1 },
    { 0, 0, PCFILTER_NODE, WavePinHost },
};
static PCFILTER_DESCRIPTOR WaveFilter = {
    0, nullptr,
    sizeof(PCPIN_DESCRIPTOR), SIZEOF_ARRAY(WavePins), WavePins,
    sizeof(PCNODE_DESCRIPTOR), SIZEOF_ARRAY(WaveNodes), WaveNodes,
    SIZEOF_ARRAY(WaveConnections), WaveConnections,
    0, nullptr
};

static bool IsOurFormat(PKSDATAFORMAT format)
{
    if (format->FormatSize < sizeof(KSDATAFORMAT_WAVEFORMATEX)
        || !IsEqualGUIDAligned(format->MajorFormat, KSDATAFORMAT_TYPE_AUDIO)
        || !IsEqualGUIDAligned(format->SubFormat, KSDATAFORMAT_SUBTYPE_PCM)
        || !IsEqualGUIDAligned(format->Specifier, KSDATAFORMAT_SPECIFIER_WAVEFORMATEX))
    {
        return false;
    }
    const WAVEFORMATEX& wave =
        reinterpret_cast<PKSDATAFORMAT_WAVEFORMATEX>(format)->WaveFormatEx;
    return wave.nChannels == Channels && wave.nSamplesPerSec == 48000
        && wave.wBitsPerSample == 16 && wave.nBlockAlign == SampleBytes;
}

class WaveMiniport : public IMiniportWaveRT, public CUnknown
{
public:
    DECLARE_STD_UNKNOWN();
    WaveMiniport() : CUnknown(nullptr) {}
    IMP_IMiniportWaveRT;
};

STDMETHODIMP_(NTSTATUS) WaveMiniport::NonDelegatingQueryInterface(REFIID iid, PVOID* object)
{
    if (!IsEqualGUIDAligned(iid, IID_IUnknown) && !IsEqualGUIDAligned(iid, IID_IMiniport)
        && !IsEqualGUIDAligned(iid, IID_IMiniportWaveRT))
    {
        *object = nullptr;
        return STATUS_INVALID_PARAMETER;
    }
    *object = PVOID(PMINIPORTWAVERT(this));
    PUNKNOWN(*object)->AddRef();
    return STATUS_SUCCESS;
}

STDMETHODIMP_(NTSTATUS) WaveMiniport::Init(PUNKNOWN, PRESOURCELIST, PPORTWAVERT)
{
    return STATUS_SUCCESS;
}

STDMETHODIMP_(NTSTATUS) WaveMiniport::GetDescription(PPCFILTER_DESCRIPTOR* description)
{
    *description = &WaveFilter;
    return STATUS_SUCCESS;
}

STDMETHODIMP_(NTSTATUS) WaveMiniport::DataRangeIntersection(
    ULONG, PKSDATARANGE, PKSDATARANGE, ULONG, PVOID, PULONG)
{
    // PortCls finds the only format by itself.
    return STATUS_NOT_IMPLEMENTED;
}

STDMETHODIMP_(NTSTATUS) WaveMiniport::GetDeviceDescription(PDEVICE_DESCRIPTION description)
{
    RtlZeroMemory(description, sizeof(*description));
    description->Version = DEVICE_DESCRIPTION_VERSION;
    description->Master = TRUE;
    description->ScatterGather = TRUE;
    description->Dma32BitAddresses = TRUE;
    description->InterfaceType = PCIBus;
    description->MaximumLength = MAXULONG;
    return STATUS_SUCCESS;
}

STDMETHODIMP_(NTSTATUS) WaveMiniport::NewStream(PMINIPORTWAVERTSTREAM* stream,
    PPORTWAVERTSTREAM port, ULONG pin, BOOLEAN capture, PKSDATAFORMAT format)
{
    *stream = nullptr;
    if (pin != WavePinHost || !capture)
    {
        return STATUS_INVALID_PARAMETER;
    }
    if (!IsOurFormat(format))
    {
        return STATUS_NO_MATCH;
    }
    MicrophoneStream* created = new (PoolTag) MicrophoneStream(port);
    if (created == nullptr)
    {
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    created->AddRef();
    const NTSTATUS status = created->Init();
    if (!NT_SUCCESS(status))
    {
        created->Release();
        return status;
    }
    *stream = PMINIPORTWAVERTSTREAM(created);
    return STATUS_SUCCESS;
}

//=============================================================================
// Topology filter: the microphone itself, and TopVNC's way in
//=============================================================================
static NTSTATUS VersionProperty(PPCPROPERTY_REQUEST request)
{
    if (request->ValueSize == 0)
    {
        request->ValueSize = sizeof(ULONG);
        return STATUS_BUFFER_OVERFLOW;
    }
    if (request->ValueSize < sizeof(ULONG))
    {
        return STATUS_BUFFER_TOO_SMALL;
    }
    const ULONG version = TOPVNC_MICROPHONE_VERSION;
    RtlCopyMemory(request->Value, &version, sizeof(version));
    request->ValueSize = sizeof(ULONG);
    return STATUS_SUCCESS;
}

static NTSTATUS SamplesProperty(PPCPROPERTY_REQUEST request)
{
    // KS copied the caller's buffer, so it cannot change or go away here.
    const ULONG size = request->ValueSize;
    if (request->Value == nullptr || size == 0 || size % SampleBytes != 0
        || size > TOPVNC_MAX_WRITE_FRAMES * SampleBytes)
    {
        return STATUS_INVALID_PARAMETER;
    }
    KIRQL irql;
    KeAcquireSpinLock(&g_ringLock, &irql);
    g_ring.Write(request->Value, size / SampleBytes);
    KeReleaseSpinLock(&g_ringLock, irql);
    return STATUS_SUCCESS;
}

static PCPROPERTY_ITEM TopologyProperties[] = {
    { &GUID_TOPVNC_MICROPHONE, TOPVNC_PROPERTY_VERSION, KSPROPERTY_TYPE_GET, VersionProperty },
    { &GUID_TOPVNC_MICROPHONE, TOPVNC_PROPERTY_SAMPLES, KSPROPERTY_TYPE_SET, SamplesProperty },
};
DEFINE_PCAUTOMATION_TABLE_PROP(TopologyAutomation, TopologyProperties);

static PCPIN_DESCRIPTOR TopologyPins[] = {
    { 0, 0, 0, nullptr,
      { 0, nullptr, 0, nullptr, SIZEOF_ARRAY(BridgeRanges), BridgeRanges,
        KSPIN_DATAFLOW_IN, KSPIN_COMMUNICATION_NONE, &KSNODETYPE_MICROPHONE, nullptr, 0 } },
    { 0, 0, 0, nullptr,
      { 0, nullptr, 0, nullptr, SIZEOF_ARRAY(BridgeRanges), BridgeRanges,
        KSPIN_DATAFLOW_OUT, KSPIN_COMMUNICATION_NONE, &KSCATEGORY_AUDIO, nullptr, 0 } },
};
static PCCONNECTION_DESCRIPTOR TopologyConnections[] = {
    { PCFILTER_NODE, TopologyPinMicrophone, PCFILTER_NODE, TopologyPinBridge },
};
// The first two are PortCls's defaults for a topology filter.
static GUID TopologyCategories[] = {
    STATICGUIDOF(KSCATEGORY_AUDIO),
    STATICGUIDOF(KSCATEGORY_TOPOLOGY),
    { 0x15b6a9d4, 0x3c0e, 0x4b57, { 0x9a, 0x41, 0x7e, 0x2d, 0x5c, 0x81, 0xf0, 0x6b } },
};
static PCFILTER_DESCRIPTOR TopologyFilter = {
    0, &TopologyAutomation,
    sizeof(PCPIN_DESCRIPTOR), SIZEOF_ARRAY(TopologyPins), TopologyPins,
    sizeof(PCNODE_DESCRIPTOR), 0, nullptr,
    SIZEOF_ARRAY(TopologyConnections), TopologyConnections,
    SIZEOF_ARRAY(TopologyCategories), TopologyCategories
};

class TopologyMiniport : public IMiniportTopology, public CUnknown
{
public:
    DECLARE_STD_UNKNOWN();
    TopologyMiniport() : CUnknown(nullptr) {}
    IMP_IMiniportTopology;
};

STDMETHODIMP_(NTSTATUS) TopologyMiniport::NonDelegatingQueryInterface(REFIID iid, PVOID* object)
{
    if (!IsEqualGUIDAligned(iid, IID_IUnknown) && !IsEqualGUIDAligned(iid, IID_IMiniport)
        && !IsEqualGUIDAligned(iid, IID_IMiniportTopology))
    {
        *object = nullptr;
        return STATUS_INVALID_PARAMETER;
    }
    *object = PVOID(PMINIPORTTOPOLOGY(this));
    PUNKNOWN(*object)->AddRef();
    return STATUS_SUCCESS;
}

STDMETHODIMP_(NTSTATUS) TopologyMiniport::Init(PUNKNOWN, PRESOURCELIST, PPORTTOPOLOGY)
{
    return STATUS_SUCCESS;
}

STDMETHODIMP_(NTSTATUS) TopologyMiniport::GetDescription(PPCFILTER_DESCRIPTOR* description)
{
    *description = &TopologyFilter;
    return STATUS_SUCCESS;
}

STDMETHODIMP_(NTSTATUS) TopologyMiniport::DataRangeIntersection(
    ULONG, PKSDATARANGE, PKSDATARANGE, ULONG, PVOID, PULONG)
{
    return STATUS_NOT_IMPLEMENTED;
}

//=============================================================================
// Driver
//=============================================================================

// Registers a port with its miniport under `name`, as in the INF.
// Takes over the caller's reference to `miniport`.
static NTSTATUS AddFilter(PDEVICE_OBJECT device, PIRP irp, PRESOURCELIST resources,
    REFCLSID portClass, PUNKNOWN miniport, PCWSTR name, PUNKNOWN* registered)
{
    *registered = nullptr;
    if (miniport == nullptr)
    {
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    PPORT port = nullptr;
    NTSTATUS status = PcNewPort(&port, portClass);
    if (NT_SUCCESS(status))
    {
        status = port->Init(device, irp, miniport, nullptr, resources);
        if (NT_SUCCESS(status))
        {
            status = PcRegisterSubdevice(device, const_cast<PWSTR>(name), port);
        }
        if (NT_SUCCESS(status))
        {
            *registered = port;
        }
        else
        {
            port->Release();
        }
    }
    miniport->Release();
    return status;
}

static NTSTATUS StartDevice(PDEVICE_OBJECT device, PIRP irp, PRESOURCELIST resources)
{
    TopologyMiniport* topologyMiniport = new (PoolTag) TopologyMiniport();
    PUNKNOWN unknown = nullptr;
    if (topologyMiniport != nullptr)
    {
        topologyMiniport->AddRef();
        unknown = PUNKNOWN(PMINIPORTTOPOLOGY(topologyMiniport));
    }
    PUNKNOWN topology = nullptr;
    NTSTATUS status = AddFilter(
        device, irp, resources, CLSID_PortTopology, unknown, L"Topology", &topology);
    if (!NT_SUCCESS(status))
    {
        return status;
    }

    WaveMiniport* waveMiniport = new (PoolTag) WaveMiniport();
    unknown = nullptr;
    if (waveMiniport != nullptr)
    {
        waveMiniport->AddRef();
        unknown = PUNKNOWN(PMINIPORTWAVERT(waveMiniport));
    }
    PUNKNOWN wave = nullptr;
    status = AddFilter(device, irp, resources, CLSID_PortWaveRT, unknown, L"Wave", &wave);
    if (NT_SUCCESS(status))
    {
        status = PcRegisterPhysicalConnection(
            device, topology, TopologyPinBridge, wave, WavePinBridge);
        wave->Release();
    }
    topology->Release();
    return status;
}

static DRIVER_ADD_DEVICE AddDevice;
static NTSTATUS AddDevice(PDRIVER_OBJECT driver, PDEVICE_OBJECT physical)
{
    return PcAddAdapterDevice(driver, physical, StartDevice, 2, 0);
}

extern "C" DRIVER_INITIALIZE DriverEntry;
extern "C" NTSTATUS DriverEntry(PDRIVER_OBJECT driver, PUNICODE_STRING registryPath)
{
    KeInitializeSpinLock(&g_ringLock);
    g_ring.Reset();
    return PcInitializeAdapterDriver(driver, registryPath, AddDevice);
}

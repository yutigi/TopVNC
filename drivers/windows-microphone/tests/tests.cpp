// The driver's logic, run as an ordinary program by build.ps1.
#include "../src/capture_clock.h"
#include "../src/sample_ring.h"
#include <cstdio>
#include <cstdlib>
#include <vector>

#define CHECK(what) \
    do { if (!(what)) { std::printf("line %d: %s\n", __LINE__, #what); std::exit(1); } } while (0)

static std::vector<short> Ramp(short from, unsigned count)
{
    std::vector<short> samples(count);
    for (unsigned i = 0; i < count; ++i) samples[i] = static_cast<short>(from + i);
    return samples;
}

static void RingStartsWithEnoughAndPlaysInOrder()
{
    static SampleRing ring;
    ring.Reset();
    std::vector<short> out(480, 7);
    ring.Read(out.data(), 480);
    for (short sample : out) CHECK(sample == 0);

    ring.Write(Ramp(1, 480).data(), 480);
    ring.Read(out.data(), 480);
    CHECK(out[0] == 0 && out[479] == 0);

    ring.Write(Ramp(481, 480).data(), 480);
    ring.Read(out.data(), 480);
    CHECK(out == Ramp(1, 480));
    ring.Read(out.data(), 480);
    CHECK(out == Ramp(481, 480));
}

static void RingRunsDryIntoSilenceAndFillsAgain()
{
    static SampleRing ring;
    ring.Reset();
    ring.Write(Ramp(1, 960).data(), 960);
    std::vector<short> out(1000, 7);
    ring.Read(out.data(), 1000);
    CHECK(out[959] == 960 && out[960] == 0 && out[999] == 0);
    ring.Write(Ramp(1, 480).data(), 480);
    ring.Read(out.data(), 10);
    CHECK(out[0] == 0);
    ring.Write(Ramp(481, 480).data(), 480);
    ring.Read(out.data(), 10);
    CHECK(out[0] == 1 && out[9] == 10);
}

static void RingDropsTheOldest()
{
    static SampleRing ring;
    ring.Reset();
    // From an odd address, as a caller may do.
    std::vector<short> in = Ramp(0, SampleRing::Capacity + 100);
    std::vector<unsigned char> bytes(in.size() * 2 + 1);
    for (size_t i = 0; i < in.size(); ++i)
    {
        bytes[1 + 2 * i] = static_cast<unsigned char>(in[i] & 0xff);
        bytes[2 + 2 * i] = static_cast<unsigned char>((in[i] >> 8) & 0xff);
    }
    ring.Write(bytes.data() + 1, static_cast<unsigned>(in.size()));
    std::vector<short> out(SampleRing::Capacity);
    ring.Read(out.data(), SampleRing::Capacity);
    CHECK(out == Ramp(100, SampleRing::Capacity));

    const short lowest[1] = { -32768 };
    ring.Reset();
    for (unsigned i = 0; i < SampleRing::Prefill; ++i) ring.Write(lowest, 1);
    ring.Read(out.data(), 1);
    CHECK(out[0] == -32768);
}

static void ClockLosesNothing(unsigned long long frequency)
{
    CaptureClock clock = {};
    clock.Reset();
    const unsigned long long start = 1234567;
    clock.Start(start, frequency);
    // An hour in uneven steps.
    unsigned long long at = start, total = 0;
    unsigned step = 1;
    while (at < start + 3600 * frequency)
    {
        at += (step = step * 7 % 9973 + 1) * frequency / 1000000 + 1;
        if (at > start + 3600 * frequency) at = start + 3600 * frequency;
        const unsigned due = clock.Advance(at, 48000);
        clock.Complete(due);
        total += due;
    }
    CHECK(total == 3600ull * 48000);
    CHECK(clock.Done() == total);
    CHECK(clock.Advance(at, 48000) == 0);
    CHECK(clock.Advance(start, 48000) == 0);
}

static void ClockPausesAndSkips()
{
    CaptureClock clock = {};
    clock.Reset();
    clock.Start(0, 1000);
    clock.Complete(clock.Advance(10, 48000));
    CHECK(clock.Done() == 480);
    // A pause of 5 s adds nothing.
    clock.Start(5010, 1000);
    CHECK(clock.Advance(5010, 48000) == 0);
    clock.Complete(clock.Advance(5020, 48000));
    CHECK(clock.Done() == 960);
    // A stall longer than the buffer moves on to the newest samples.
    const unsigned due = clock.Advance(6020, 480);
    CHECK(due == 480);
    clock.Complete(due);
    CHECK(clock.Done() == 960 + 48000);
    // Years of running do not overflow.
    clock.Reset();
    clock.Start(0, 10000000);
    clock.Advance(10ull * 365 * 86400 * 10000000, 480);
    CHECK(clock.Done() + 480 == 10ull * 365 * 86400 * 48000);
}

int main()
{
    RingStartsWithEnoughAndPlaysInOrder();
    RingRunsDryIntoSilenceAndFillsAgain();
    RingDropsTheOldest();
    ClockLosesNothing(10000000);
    ClockLosesNothing(24000000);
    ClockLosesNothing(3579545);
    ClockPausesAndSkips();
    std::puts("driver logic: passed");
}

// How many samples a microphone would have recorded by now.
// No Windows types, so that tests run it as an ordinary program.
#pragma once

class CaptureClock
{
public:
    static const unsigned long long Rate = 48000;

    void Reset()
    {
        m_base = 0;
        m_done = 0;
    }

    // Starts, or goes on after a pause, at `ticks` of a clock with `frequency`.
    void Start(unsigned long long ticks, unsigned long long frequency)
    {
        m_base = m_done;
        m_start = ticks;
        m_frequency = frequency;
    }

    // The samples due since the last call. More than `limit` are skipped, not
    // returned: after a long stall only the newest fit the buffer.
    unsigned Advance(unsigned long long ticks, unsigned limit)
    {
        const unsigned long long elapsed = ticks > m_start ? ticks - m_start : 0;
        // Whole seconds apart, so that the product cannot overflow.
        const unsigned long long target = m_base
            + elapsed / m_frequency * Rate
            + elapsed % m_frequency * Rate / m_frequency;
        if (target <= m_done)
        {
            return 0;
        }
        unsigned long long due = target - m_done;
        if (due > limit)
        {
            m_done = target - limit;
            due = limit;
        }
        return static_cast<unsigned>(due);
    }

    void Complete(unsigned samples) { m_done += samples; }

    unsigned long long Done() const { return m_done; }

private:
    unsigned long long m_base;
    unsigned long long m_done;
    unsigned long long m_start;
    unsigned long long m_frequency;
};

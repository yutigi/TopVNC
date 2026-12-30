// Samples on their way from TopVNC to the app that records.
// No Windows types and no locks, so that tests run it as an ordinary program.
#pragma once

class SampleRing
{
public:
    // At most 60 ms waits here; the oldest is dropped first.
    static const unsigned Capacity = 2880;
    // Playing starts, or starts again after running dry, with 20 ms.
    static const unsigned Prefill = 960;

    void Reset()
    {
        m_first = 0;
        m_count = 0;
        m_playing = false;
    }

    // `samples` need not be aligned.
    void Write(const void* samples, unsigned count)
    {
        const unsigned char* bytes = static_cast<const unsigned char*>(samples);
        for (unsigned i = 0; i < count; ++i)
        {
            if (m_count == Capacity)
            {
                m_first = (m_first + 1) % Capacity;
                --m_count;
            }
            m_samples[(m_first + m_count) % Capacity] =
                static_cast<short>(bytes[2 * i] | (bytes[2 * i + 1] << 8));
            ++m_count;
        }
    }

    // Fills all of `samples`, with silence where there is no sound.
    void Read(short* samples, unsigned count)
    {
        if (m_count >= Prefill)
        {
            m_playing = true;
        }
        for (unsigned i = 0; i < count; ++i)
        {
            if (m_playing && m_count == 0)
            {
                m_playing = false;
            }
            if (!m_playing)
            {
                samples[i] = 0;
                continue;
            }
            samples[i] = m_samples[m_first];
            m_first = (m_first + 1) % Capacity;
            --m_count;
        }
    }

private:
    short m_samples[Capacity];
    unsigned m_first;
    unsigned m_count;
    bool m_playing;
};

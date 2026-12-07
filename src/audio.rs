use anyhow::{Context, Result};

pub fn samples_to_wav(samples: &[i16], sample_rate: u32) -> Result<Vec<u8>> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: crate::BITS_PER_SAMPLE,
        sample_format: hound::SampleFormat::Int,
    };
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut writer =
            hound::WavWriter::new(&mut cursor, spec).context("Failed to create WAV writer")?;
        for &sample in samples {
            writer.write_sample(sample)?;
        }
        writer.finalize().context("Failed to finalize WAV")?;
    }
    Ok(cursor.into_inner())
}

pub fn wav_to_flac(wav_data: &[u8], sample_rate: u32) -> Result<Vec<u8>> {
    // Parse WAV file to get PCM samples
    let mut cursor = std::io::Cursor::new(wav_data);
    let reader = hound::WavReader::new(&mut cursor).context("Failed to parse WAV data")?;

    let samples: Vec<i32> = reader
        .into_samples::<i16>()
        .map(|s| s.map(|x| x as i32))
        .collect::<Result<Vec<_>, _>>()
        .context("Failed to read WAV samples")?;

    let mut flac = std::io::Cursor::new(Vec::new());
    let mut writer = flac_codec::encode::FlacSampleWriter::new(
        &mut flac,
        flac_codec::encode::Options::default(),
        sample_rate,
        crate::BITS_PER_SAMPLE.into(),
        1, // mono
        Some(samples.len() as u64),
    )
    .context("Failed to create FLAC encoder")?;
    writer.write(&samples).context("Failed to encode FLAC")?;
    writer.finalize().context("Failed to finalize FLAC")?;

    Ok(flac.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_to_flac_round_trips_samples() {
        let samples: Vec<i16> = (0..10_000)
            .map(|i| ((i * 37) % 2000 - 1000) as i16)
            .collect();
        let wav = samples_to_wav(&samples, 16_000).unwrap();

        let flac = wav_to_flac(&wav, 16_000).unwrap();

        let mut reader =
            flac_codec::decode::FlacSampleReader::new(std::io::Cursor::new(flac)).unwrap();
        let mut decoded = Vec::new();
        reader.read_to_end(&mut decoded).unwrap();
        let expected: Vec<i32> = samples.iter().map(|&s| s.into()).collect();
        assert_eq!(decoded, expected);
    }
}

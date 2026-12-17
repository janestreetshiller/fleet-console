//! Bounded portable separable Gaussian convolution for inverse-outline masks.
//! This module has no platform or GPU dependency so its optimized kernel can be
//! measured independently without rebuilding the whole framework in release.

pub(crate) struct Gaussian {
    radius: usize,
    weights: Vec<f32>,
}
impl Gaussian {
    pub(crate) fn new(sigma: f32) -> Result<Self, String> {
        if !sigma.is_finite() || !(0.0..=32.0).contains(&sigma) {
            return Err("invalid contour Gaussian sigma".into());
        }
        let radius = (3. * sigma).ceil() as usize;
        let mut weights = (0..2 * radius + 1)
            .map(|index| {
                let distance = index as f32 - radius as f32;
                if sigma == 0. {
                    1.
                } else {
                    (-0.5 * (distance / sigma).powi(2)).exp()
                }
            })
            .collect::<Vec<_>>();
        let sum: f32 = weights.iter().sum();
        if !sum.is_finite() || sum <= 0. || weights.iter().any(|value| !value.is_finite()) {
            return Err("nonfinite contour Gaussian normalization".into());
        }
        for weight in &mut weights {
            *weight /= sum;
        }
        Ok(Self { radius, weights })
    }
    #[cfg(test)]
    pub(crate) fn inverse(
        &self,
        outline: &[u8],
        width: usize,
        height: usize,
        maximum_work: usize,
    ) -> Result<(Vec<f32>, usize), String> {
        self.inverse_cancellable(outline, width, height, maximum_work, || false)
    }
    pub(crate) fn inverse_cancellable(
        &self,
        outline: &[u8],
        width: usize,
        height: usize,
        maximum_work: usize,
        mut canceled: impl FnMut() -> bool,
    ) -> Result<(Vec<f32>, usize), String> {
        let pixels = width
            .checked_mul(height)
            .ok_or("contour Gaussian dimensions overflow")?;
        if width == 0
            || height == 0
            || width > 4096
            || height > 4096
            || pixels > 4 * 1024 * 1024
            || outline.len() != pixels
        {
            return Err("invalid contour Gaussian input".into());
        }
        let mut work = pixels
            .checked_mul(2)
            .ok_or("contour Gaussian work overflow")?;
        if work > maximum_work {
            return Err("contour Gaussian work budget exceeded".into());
        }
        let taps = self.weights.len();
        let mut horizontal = vec![0_f32; pixels];
        let mut prefix = vec![0_u64; width + 1];
        let mut padded = vec![1_f32; width + 2 * self.radius];
        let mut previous: Option<(&[u8], &[f32])> = None;
        for (input, output) in outline
            .chunks_exact(width)
            .zip(horizontal.chunks_exact_mut(width))
        {
            if canceled() {
                return Err("contour preparation superseded".into());
            }
            // Equal outline rows have exactly the same ordered tap inputs.
            if let Some((last_input, last_output)) = previous
                && last_input == input
            {
                output.copy_from_slice(last_output);
                continue;
            }
            prefix[0] = 0;
            for (x, &alpha) in input.iter().enumerate() {
                prefix[x + 1] = prefix[x] + u64::from(alpha);
                padded[x + self.radius] = 1. - f32::from(alpha) / 255.;
            }
            for (x, output) in output.iter_mut().enumerate() {
                let low = x.saturating_sub(self.radius);
                let high = (x + self.radius + 1).min(width);
                let sum = prefix[high] - prefix[low];
                *output = if sum == 0 {
                    1.
                } else if sum == 255 * taps as u64 {
                    0.
                } else {
                    work = work
                        .checked_add(taps)
                        .ok_or("contour Gaussian work overflow")?;
                    if work > maximum_work {
                        return Err("contour Gaussian work budget exceeded".into());
                    }
                    dot(&padded[x..x + taps], &self.weights)
                };
            }
            previous = Some((input, output));
        }
        // Tile the transpose once so the vertical dot products read contiguous
        // memory. Each reduction preserves the original increasing-tap order.
        let mut transposed = vec![0_f32; pixels];
        for block_y in (0..height).step_by(32) {
            if canceled() {
                return Err("contour preparation superseded".into());
            }
            for block_x in (0..width).step_by(32) {
                for y in block_y..(block_y + 32).min(height) {
                    for x in block_x..(block_x + 32).min(width) {
                        transposed[x * height + y] = horizontal[y * width + x];
                    }
                }
            }
        }
        drop(horizontal);
        let mut output = vec![0_f32; pixels];
        let mut zeroes = vec![0_u32; height + 1];
        let mut ones = vec![0_u32; height + 1];
        let mut padded = vec![1_f32; height + 2 * self.radius];
        let mut previous: Option<(&[f32], usize)> = None;
        for (x, column) in transposed.chunks_exact(height).enumerate() {
            if canceled() {
                return Err("contour preparation superseded".into());
            }
            // Finite, nonnegative intermediate values contain only positive
            // zero, so equality also preserves bitwise convolution inputs.
            if let Some((last_input, last_x)) = previous
                && last_input == column
            {
                for y in 0..height {
                    output[y * width + x] = output[y * width + last_x];
                }
                previous = Some((column, x));
                continue;
            }
            padded[self.radius..self.radius + height].copy_from_slice(column);
            zeroes[0] = 0;
            ones[0] = 0;
            for (y, &value) in column.iter().enumerate() {
                zeroes[y + 1] = zeroes[y] + u32::from(value == 0.);
                ones[y + 1] = ones[y] + u32::from(value == 1.);
            }
            for y in 0..height {
                let low = y.saturating_sub(self.radius);
                let high = (y + self.radius + 1).min(height);
                let outside = taps - (high - low);
                output[y * width + x] = if zeroes[high] - zeroes[low] == taps as u32 {
                    0.
                } else if ones[high] - ones[low] + outside as u32 == taps as u32 {
                    1.
                } else {
                    work = work
                        .checked_add(taps)
                        .ok_or("contour Gaussian work overflow")?;
                    if work > maximum_work {
                        return Err("contour Gaussian work budget exceeded".into());
                    }
                    dot(&padded[y..y + taps], &self.weights)
                };
            }
            previous = Some((column, x));
        }
        Ok((output, work))
    }
}
fn dot(values: &[f32], weights: &[f32]) -> f32 {
    values
        .iter()
        .zip(weights)
        .fold(0., |sum, (&value, &weight)| sum + value * weight)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    // Original reference: every horizontal and vertical tap, the same Gaussian
    // weights and inverse coverage, with unit background outside the input.
    pub(crate) fn reference(
        kernel: &Gaussian,
        input: &[u8],
        width: usize,
        height: usize,
    ) -> Vec<f32> {
        let mut horizontal = vec![0_f32; input.len()];
        let mut output = horizontal.clone();
        for y in 0..height {
            for x in 0..width {
                horizontal[y * width + x] = kernel
                    .weights
                    .iter()
                    .enumerate()
                    .map(|(tap, weight)| {
                        let sx = x as isize + tap as isize - kernel.radius as isize;
                        let value = if (0..width as isize).contains(&sx) {
                            1. - f32::from(input[y * width + sx as usize]) / 255.
                        } else {
                            1.
                        };
                        value * weight
                    })
                    .sum();
            }
        }
        for y in 0..height {
            for x in 0..width {
                output[y * width + x] = kernel
                    .weights
                    .iter()
                    .enumerate()
                    .map(|(tap, weight)| {
                        let sy = y as isize + tap as isize - kernel.radius as isize;
                        let value = if (0..height as isize).contains(&sy) {
                            horizontal[sy as usize * width + x]
                        } else {
                            1.
                        };
                        value * weight
                    })
                    .sum();
            }
        }
        output
    }
    #[test]
    fn exact_tap_kernel_matches_reference_within_one_coverage_lsb() {
        let (width, height) = (113, 79);
        let cases = [
            vec![0_u8; width * height],
            vec![255_u8; width * height],
            (0..width * height)
                .map(|index| ((index * 97 + index / width * 43) % 256) as u8)
                .collect(),
            (0..width * height)
                .map(|index| {
                    let (x, y) = (index % width, index / width);
                    if (13..100).contains(&x)
                        && (9..70).contains(&y)
                        && !((35..70).contains(&x) && (21..55).contains(&y))
                    {
                        255
                    } else {
                        0
                    }
                })
                .collect(),
        ];
        for sigma in [0., 1e-30, f32::MIN_POSITIVE, 0.5, 1., 4., 8., 32.] {
            let kernel = Gaussian::new(sigma).unwrap();
            for input in &cases {
                let expected = reference(&kernel, input, width, height);
                let (actual, _) = kernel
                    .inverse(input, width, height, 64 * 1024 * 1024)
                    .unwrap();
                assert!(actual.iter().all(|value| value.is_finite()));
                assert!(expected.iter().all(|value| value.is_finite()));
                let error = actual
                    .iter()
                    .zip(&expected)
                    .map(|(a, b)| {
                        ((a.clamp(0., 1.) * 255.).round() as i16
                            - (b.clamp(0., 1.) * 255.).round() as i16)
                            .unsigned_abs()
                    })
                    .max()
                    .unwrap();
                assert!(error <= 1, "sigma={sigma}, max byte error={error}");
            }
        }
    }
    #[test]
    fn repeated_rows_preserve_coverage_budget_and_cancellation() {
        let (width, height) = (129, 513);
        let kernel = Gaussian::new(4.).unwrap();
        let taps = kernel.weights.len();
        let budget = 2 * width * height + taps * (width + 2 * kernel.radius * (width + height));
        let input = vec![255_u8; width * height];
        let (actual, work) = kernel.inverse(&input, width, height, budget).unwrap();
        assert!(work <= budget);
        for (actual, expected) in actual.iter().zip(reference(&kernel, &input, width, height)) {
            assert!((actual - expected).abs() <= 1e-5);
        }
        let complex = (0..width * height)
            .map(|index| ((index * 97 + index / width * 43) % 256) as u8)
            .collect::<Vec<_>>();
        assert!(kernel.inverse(&complex, width, height, budget).is_err());
        let mut polls = 0;
        let error = kernel
            .inverse_cancellable(&input, width, height, usize::MAX, || {
                polls += 1;
                polls == 3
            })
            .unwrap_err();
        assert!(error.contains("superseded"));
        assert_eq!(polls, 3);
    }

    #[test]
    fn repeated_columns_preserve_coverage_budget_and_cancellation() {
        let (width, height) = (513, 129);
        let kernel = Gaussian::new(4.).unwrap();
        let taps = kernel.weights.len();
        let budget = 2 * width * height + taps * (width + height * (2 * kernel.radius + 1));
        let input = vec![255_u8; width * height];
        let (actual, work) = kernel.inverse(&input, width, height, budget).unwrap();
        assert!(work <= budget);
        for (actual, expected) in actual.iter().zip(reference(&kernel, &input, width, height)) {
            assert!((actual - expected).abs() <= 1e-5);
        }
        let mut polls = 0;
        let cancel_at = height + height.div_ceil(32) + 20;
        let error = kernel
            .inverse_cancellable(&input, width, height, usize::MAX, || {
                polls += 1;
                polls == cancel_at
            })
            .unwrap_err();
        assert!(error.contains("superseded"));
        assert_eq!(polls, cancel_at);
    }

    #[test]
    fn invalid_input_or_excess_work_is_refused() {
        assert!(Gaussian::new(f32::NAN).is_err());
        assert!(Gaussian::new(32.1).is_err());
        let kernel = Gaussian::new(8.).unwrap();
        assert!(kernel.inverse(&[], 0, 1, 100).is_err());
        assert!(kernel.inverse(&[0], 2, 1, 100).is_err());
        assert!(kernel.inverse(&[127; 100], 10, 10, 200).is_err());
    }
}

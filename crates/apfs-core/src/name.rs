//! File name comparison and the directory hash.

use unicode_normalization::UnicodeNormalization;

#[derive(Clone, Copy)]
pub struct NameRules {
    pub fold_case: bool,
}

impl NameRules {
    fn normalize(self, name: &str) -> impl Iterator<Item = char> + '_ {
        name.nfd().flat_map(move |c| {
            let (lower, same) = if self.fold_case { (Some(c.to_lowercase()), None) } else { (None, Some(c)) };
            lower.into_iter().flatten().chain(same)
        })
    }

    pub fn equal(self, a: &str, b: &str) -> bool {
        a == b || self.normalize(a).eq(self.normalize(b))
    }

    /// The 22-bit hash that orders entries within a directory.
    pub fn hash(self, name: &str) -> u32 {
        let crc = self
            .normalize(name)
            .flat_map(|c| (c as u32).to_le_bytes())
            .fold(u32::MAX, |crc, b| (crc >> 8) ^ CRC32C[((crc ^ b as u32) & 0xFF) as usize]);
        crc & 0x3F_FFFF
    }
}

static CRC32C: [u32; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut bit = 0;
        while bit < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0x82F6_3B78 } else { c >> 1 };
            bit += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};

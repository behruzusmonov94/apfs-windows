//! File name comparison and the directory hash.

use caseless::Caseless;
use unicode_normalization::UnicodeNormalization;

#[derive(Clone, Copy)]
pub struct NameRules {
    pub fold_case: bool,
}

impl NameRules {
    fn normalize(self, name: &str) -> impl Iterator<Item = char> + '_ {
        // Exactly one of the two halves yields characters.
        let (folded, plain) = if self.fold_case { (name, "") } else { ("", name) };
        folded.nfd().default_case_fold().chain(plain.nfd())
    }

    pub fn equal(self, a: &str, b: &str) -> bool {
        a == b || self.normalize(a).eq(self.normalize(b))
    }

    /// Whether our case tables cover the name. The standard library's are newer,
    /// so letters that only it knows how to fold would be hashed wrongly.
    pub fn can_hash(self, name: &str) -> bool {
        !self.fold_case
            || name.nfd().all(|c| {
                let known = std::iter::once(c).default_case_fold().ne(std::iter::once(c));
                known || c.to_lowercase().eq(std::iter::once(c))
            })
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

use bip39::{Error, Language, Mnemonic};

use super::ParseMnemonic;

impl ParseMnemonic for &str {
    fn parse_mnemonic(&self) -> Result<Mnemonic, Error> {
        let language = Language::English;
        let mut words = Vec::new();

        for (position, token) in self.split_whitespace().enumerate() {
            let word = token.to_ascii_lowercase();

            // English BIP39 abbreviations need four letters, but "art" is a complete word
            let resolved = match language.words_by_prefix(&word) {
                [only] if word.len() >= 4 => *only,
                [first, ..] if *first == word => *first,
                _ => return Err(Error::UnknownWord(position)),
            };

            words.push(resolved);
        }

        Mnemonic::parse_in_normalized(language, &words.join(" "))
    }
}

impl ParseMnemonic for String {
    fn parse_mnemonic(&self) -> Result<Mnemonic, Error> {
        self.as_str().parse_mnemonic()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unknown_words_instead_of_dropping_them() {
        let phrase = format!("{}typoo about", "abandon ".repeat(11));
        assert_eq!(phrase.parse_mnemonic(), Err(Error::UnknownWord(11)));
    }

    #[test]
    fn rejects_short_prefixes_instead_of_guessing() {
        for prefix in ["a", "ab", "aba"] {
            let phrase = format!("{prefix} {}about", "abandon ".repeat(10));
            assert_eq!(phrase.parse_mnemonic(), Err(Error::UnknownWord(0)));
        }
    }

    #[test]
    fn accepts_four_letter_prefixes_and_complete_short_words() {
        let phrase = format!("  {}ART\n", "ABAN\t".repeat(23));
        assert_eq!(phrase.parse_mnemonic().unwrap(), Mnemonic::from_entropy(&[0; 32]).unwrap());
    }
}

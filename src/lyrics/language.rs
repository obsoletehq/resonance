//! What the script of a title says about the language sung.

/// An ISO code, or `auto` when the letters do not tell.
pub fn guess(text: &str) -> &'static str {
    let letters: Vec<char> = text.chars().filter(|c| c.is_alphabetic()).collect();
    let cyrillic = letters
        .iter()
        .filter(|c| matches!(c, '\u{0400}'..='\u{052F}'))
        .count();
    if cyrillic * 2 <= letters.len() {
        return "auto";
    }
    let ukrainian = text.to_lowercase().contains(['і', 'ї', 'є', 'ґ']);
    if ukrainian { "uk" } else { "ru" }
}

/// Whether the first alphabetic character in `text` belongs to a right-to-left script.
pub fn is_rtl(text: &str) -> bool {
    text.chars().find(|c| c.is_alphabetic()).is_some_and(
        |c| matches!(u32::from(c), 0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF),
    )
}

#[cfg(test)]
mod tests {
    use super::{guess, is_rtl};

    #[test]
    fn the_script_tells_cyrillic_languages() {
        assert_eq!(guess("Группа крови Кино"), "ru");
        assert_eq!(guess("Обійми Океан Ельзи"), "uk");
        assert_eq!(guess("One More Time Daft Punk"), "auto");
        assert_eq!(guess("123"), "auto");
    }

    #[test]
    fn detects_rtl_scripts() {
        assert!(is_rtl("مرحبا"));
        assert!(is_rtl("שלום"));
        assert!(!is_rtl("hello"));
        assert!(!is_rtl("123"));
    }
}

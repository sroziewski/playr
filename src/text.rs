//! Text matching shared by the windows that search or filter by name.

/// Lower case without diacritics, so "lodz" finds "Łódź" and "zolw" finds "Żółw".
pub fn normalize(s: &str) -> String {
    s.chars()
        .flat_map(char::to_lowercase)
        .map(|c| match c {
            'ą' | 'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => 'a',
            'ć' | 'č' | 'ç' => 'c',
            'ę' | 'è' | 'é' | 'ê' | 'ë' | 'ě' => 'e',
            'ł' => 'l',
            'ń' | 'ñ' | 'ň' => 'n',
            'ó' | 'ò' | 'ô' | 'õ' | 'ö' => 'o',
            'ś' | 'š' => 's',
            'ź' | 'ż' | 'ž' => 'z',
            'ì' | 'í' | 'î' | 'ï' => 'i',
            'ù' | 'ú' | 'û' | 'ü' | 'ů' => 'u',
            'ý' | 'ÿ' => 'y',
            'ř' => 'r',
            'ť' => 't',
            'ď' => 'd',
            c if c.is_alphanumeric() => c,
            _ => ' ',
        })
        .collect()
}

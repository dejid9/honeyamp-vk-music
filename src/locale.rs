use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Lang {
    Ru,
    #[default]
    En,
}

impl Lang {
    pub fn from_locale(locale: Option<&str>) -> Self {
        match locale.and_then(|s| s.split(['-', '_']).next()) {
            Some(code) if code.eq_ignore_ascii_case("ru") => Self::Ru,
            _ => Self::En,
        }
    }

    pub fn is_ru(self) -> bool {
        self == Self::Ru
    }

    pub fn text(self, ru: &'static str, en: &'static str) -> &'static str {
        if self.is_ru() { ru } else { en }
    }
}

pub fn tracks_count(count: u64, lang: Lang) -> String {
    if lang.is_ru() {
        let noun = match (count % 100, count % 10) {
            (11..=14, _) => "треков",
            (_, 1) => "трек",
            (_, 2..=4) => "трека",
            _ => "треков",
        };
        format!("{count} {noun}")
    } else if count == 1 {
        "1 track".into()
    } else {
        format!("{count} tracks")
    }
}

pub fn genre_name(id: u64, lang: Lang) -> Option<&'static str> {
    let (ru, en) = match id {
        1 => ("Рок", "Rock"),
        2 => ("Поп", "Pop"),
        3 => ("Рэп и хип-хоп", "Rap & Hip-Hop"),
        4 => ("Лёгкая музыка", "Easy Listening"),
        5 => ("Хаус и дэнс", "House & Dance"),
        6 => ("Альтернатива", "Alternative"),
        7 => ("Инструментальная", "Instrumental"),
        8 => ("Метал", "Metal"),
        9 => ("Дабстеп", "Dubstep"),
        10 => ("Джаз и блюз", "Jazz & Blues"),
        11 => ("Драм-н-бэйс", "Drum & Bass"),
        12 => ("Транс", "Trance"),
        13 => ("Шансон", "Chanson"),
        14 => ("Этническая", "Ethnic"),
        15 => ("Акустика и вокал", "Acoustic & Vocal"),
        16 => ("Регги", "Reggae"),
        17 => ("Классическая", "Classical"),
        18 => ("Инди-поп", "Indie Pop"),
        19 => ("Спич", "Speech"),
        21 => ("Альтернативный метал", "Alternative Metal"),
        22 => ("Электропоп и диско", "Electropop & Disco"),
        1001 => ("Другое", "Other"),
        _ => return None,
    };
    Some(lang.text(ru, en))
}

pub fn action_labels(lang: Lang) -> Value {
    if lang.is_ru() {
        json!({
            "like": "Добавить в мою музыку",
            "unlike": "Удалить из моей музыки"
        })
    } else {
        json!({
            "like": "Add to My Music",
            "unlike": "Remove from My Music"
        })
    }
}

pub fn categories(lang: Lang) -> Value {
    json!([
        {"title": lang.text("Треки", "Tracks"), "prefix": "track:"},
        {"title": lang.text("Исполнители", "Artists"), "prefix": "artist:"},
        {"title": lang.text("Альбомы", "Albums"), "prefix": "album:"},
        {"title": lang.text("Плейлисты", "Playlists"), "prefix": "playlist:"},
        {"title": lang.text("По тексту", "Lyrics"), "prefix": "lyrics:"}
    ])
}

pub fn tab_title(id: &str, lang: Lang) -> &'static str {
    match id {
        "home" => lang.text("Главная", "Home"),
        "library-tracks" => lang.text("Мои треки", "My tracks"),
        "library-playlists" => lang.text("Плейлисты", "Playlists"),
        "library-albums" => lang.text("Альбомы", "Albums"),
        "explore" => lang.text("Обзор", "Explore"),
        _ => "",
    }
}

pub fn back_home(lang: Lang) -> &'static str {
    lang.text("← Главная", "← Home")
}

pub fn back_explore(lang: Lang) -> &'static str {
    lang.text("← Обзор", "← Explore")
}

pub fn back_artist(lang: Lang) -> &'static str {
    lang.text("← К исполнителю", "← Artist")
}

pub fn search_category_label(kind: &str, lang: Lang) -> &'static str {
    match kind {
        "track" => lang.text("Треки", "Tracks"),
        "artist" => lang.text("Исполнители", "Artists"),
        "album" => lang.text("Альбомы", "Albums"),
        "playlist" => lang.text("Плейлисты", "Playlists"),
        "lyrics" => lang.text("По тексту", "Lyrics"),
        _ => lang.text("Поиск", "Search"),
    }
}

/// Primary VK genre IDs for `audio.getPopular` browsable genre tiles.
pub const CURATED_GENRE_IDS: &[u64] = &[
    2, 3, 1, 5, 18, 8, 6, 10, 14, 22, 11, 12, 9, 15, 16, 17, 7, 4, 13, 21, 19, 1001,
];

/// Mood, discovery, and language mixes matching keys observed in `audio.getStreamMixSettings`.
/// `(mix_key, option_group, option_id, ru_title, en_title, ru_sub, en_sub)`
pub const CURATED_MOODS: &[(&str, &str, &str, &str, &str, &str, &str)] = &[
    ("vibe-happy", "vibes", "happy", "Радостно", "Happy", "Микс по настроению", "Mood mix"),
    ("vibe-active", "vibes", "active", "Активно", "Active", "Микс по настроению", "Mood mix"),
    ("vibe-calm", "vibes", "calm", "Спокойно", "Calm", "Микс по настроению", "Mood mix"),
    ("vibe-sad", "vibes", "sad", "Грустно", "Sad", "Микс по настроению", "Mood mix"),
    ("vibe-love", "vibes", "love", "Любовь", "Love", "Микс по настроению", "Mood mix"),
    ("rec-fresh", "recognitions", "fresh", "Свежее", "Fresh", "По новизне", "By freshness"),
    ("rec-unknown", "recognitions", "unknown", "Открытия", "Discoveries", "Незнакомые треки", "Unfamiliar tracks"),
    ("rec-known", "recognitions", "known", "Любимое", "Familiar", "Знакомые треки", "Familiar tracks"),
    ("lang-instrumental", "langs", "instrumental", "Инструментал", "Instrumental", "Без слов", "No vocals"),
    ("lang-ru", "langs", "ru", "Русское", "Russian", "По языку", "By language"),
    ("lang-international", "langs", "international", "Зарубежное", "International", "По языку", "By language"),
];

pub fn mood_option(mix_key: &str) -> Option<(&'static str, &'static str, &'static str, &'static str)> {
    CURATED_MOODS
        .iter()
        .find(|(key, ..)| *key == mix_key)
        .map(|(_, group, opt, ru, en, ..)| (*group, *opt, *ru, *en))
}

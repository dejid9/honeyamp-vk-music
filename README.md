# VK Music for honeyamp

VK (VKontakte) is a Russian social network, so this plugin is intended primarily for Russian-speaking users.

[Русский](#русский) · [English](#english)

![VK Music in honeyamp](assets/screenshots/home.jpg)

---

## Русский

Песочничный WebAssembly-плагин (`dejid9.vk-music`) для **honeyamp 0.5.0+**.

### Вкладки
- **Главная** — баннер «VK Микс», свои плейлисты, альбомы, треки и рекомендации.
- **Мои треки** — аудиозаписи аккаунта с дисковым индексом для `Ctrl+Alt+Space`.
- **Плейлисты** — собственные и сохранённые плейлисты.
- **Альбомы** — сохранённые альбомы.
- **Обзор** — жанры, настроения и занятия, алгоритмические и редакционные подборки, баннеры, «Микс по артистам», «Музыка друзей», «Ещё разделы».

### Функции
- Бесконечный поток рекомендаций **VK Микс**.
- Поиск по каталогу ВК (`Ctrl+Alt+Space` — сначала мгновенно по кэшированной библиотеке, затем онлайн) с отметками «Моей музыки».
- Добавление и удаление треков, альбомов и плейлистов в «Мою музыку».
- Редактирование своих плейлистов (`Shift+P` / меню трека): добавление треков (включая «Недавно прослушанные» и кэш «Моих треков») и удаление конкретной позиции с проверкой смещения, включая недоступные треки. Чужие и скопированные (`original`) плейлисты защищены.
- Три вида отображения треков: список, компактные столбцы, сетка обложек.
- Буферизованный `GET`-режим (`buffered_audio`) с перемоткой по загруженному и кэшированием на всех CDN-узлах ВК, включая `psv4`.
- Ленивый автопоиск обложки при воспроизведении трека без обложки ВК (`VK → iTunes → Deezer`) со строгим скорингом по названию, исполнителю, альбому, длительности и версии трека.

### Настройки
- **Начальный экран:** Главная / Мои треки.
- **Вид списка треков:** Список / Компактные столбцы / Сетка.
- **Режим перемотки и кэширования:** Буферизованный / Авто (`Range/ETag` на `cs*`, буфер на `psv4`) / `Range/ETag`.
- **Автопоиск обложки трека:** ВК + интернет (`iTunes / Deezer`) / Только ВК / Выкл.

### Особенности
- Чистый Wasm без нативного кода, консольных окон и подпроцессов.
- Куки (`remixsid`, опционально `p`, `l`, `remixnsid`) подставляет сам плеер только в `login.vk.ru`; токен хранится через `secrets.*` и уходит только в `web.api.vk.ru`. В `iTunes` и `Deezer` секреты не передаются.
- Для получения кук на Windows в [Releases](https://github.com/dejid9/honeyamp-vk-music/releases) приложен `vk-login-helper.exe` (WebView2, временный профиль удаляется при закрытии, есть закрепление поверх окон и флаг `--on-top`).

### Ограничения
- Онлайн-радио FM (HLS `.m3u8` / `.aacp`) пока не поддерживается самим `honeyamp` (запланировано после `0.5.0`).
- Форма входа `honeyamp` показывает только простой текст в подписях полей (без кликабельных ссылок).
- Ручную установку `.hamp` нельзя обновлять из каталога — при переходе на каталог удалите её один раз.
- Основная ветка — `feat/wasm` (имя сохранено для совместимости ссылок на обложки в прошлых релизах); старая нативная версия — в теге `native-v0.2.2`.

### Установка
- **Из каталога** (**Настройки → Плагины → Каталоги → Добавить каталог… → Доверять и подключить**):
  - URL: `https://raw.githubusercontent.com/dejid9/honeyamp-vk-music/feat/wasm/catalog/plugins.json`
  - Ключ Ed25519: `c702806b012d4fea8768c2d939c881b5af256050aa0e4f6b71c04e25215d7364`
- **Вручную:** скачайте `dejid9.vk-music-*.hamp` и `vk-login-helper.exe` из [Releases](https://github.com/dejid9/honeyamp-vk-music/releases) → **Настройки → Плагины → Установить из файла…**.

---

## English

Sandboxed WebAssembly plugin (`dejid9.vk-music`) for **honeyamp 0.5.0+**.

- **Tabs:** Home (`VK Mix`, personal playlists/albums/tracks), My tracks, Playlists, Albums, Explore (genres, moods, editorial/algorithmic mixes, banners, artist mixes, friends' music).
- **Features:** instant library-first search (`Ctrl+Alt+Space`) with liked markers, My Music like/unlike, personal playlist editing (`Shift+P`, add + verified entry removal incl. unavailable rows), list/columns/grid layouts, buffered single-GET playback with seeking & cache across all VK CDN nodes (`psv4` included), and lazy per-track missing cover lookup (`VK → iTunes → Deezer`) with strict Picard-inspired scoring.
- **Settings:** start tab, track list layout, playback seeking mode (`buffered` / `auto` / `seekable`), and cover lookup (`vk-and-web` / `vk` / `off`).
- **Security:** pure Wasm (no native code). Cookies are injected by `honeyamp` only for `login.vk.ru`; tokens only for `web.api.vk.ru`. Windows cookie helper `vk-login-helper.exe` (WebView2, always-on-top toggle, temp profile cleaned on exit) is attached to [Releases](https://github.com/dejid9/honeyamp-vk-music/releases).
- **Limitations:** live FM radio (HLS `.m3u8` / `.aacp`) is unsupported by `honeyamp` until after `0.5.0`; sign-in labels are plain text only; a manual `.hamp` install must be uninstalled once before switching to the catalog.
- **Catalog:** `https://raw.githubusercontent.com/dejid9/honeyamp-vk-music/feat/wasm/catalog/plugins.json` · Ed25519 key: `c702806b012d4fea8768c2d939c881b5af256050aa0e4f6b71c04e25215d7364`.

License: GPL-3.0-or-later

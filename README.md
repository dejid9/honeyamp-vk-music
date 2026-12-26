# VK Music for honeyamp (Wasm branch — `honeyamp` 0.5.0 draft API)

Песочничная **WebAssembly (`runtime: "wasm"`)** версия плагина **ВК Музыки**, подготовленная по черновику спецификации `plugin-web-requests.md` для будущего `honeyamp 0.5.0` (`http.request`, `web_request`, `session`, `secrets.*`, `http.probe_audio`).

> [!IMPORTANT]
> Эта ветка (`feat/wasm`) **не совместима** с текущим `honeyamp 0.4.0` — она требует будущую сборку `honeyamp 0.5.0` с поддержкой `web_request`, `session`, `http.request`, `secrets.*` и `http.probe_audio`. Текущая рабочая нативная версия для Windows остаётся в ветке `main` (`v0.2.1`).

## Особенности Wasm-версии (`0.3.0`)

- **Ноль нативного кода**: нет `native_code`, `windows-sys`, `ureq`, `wry`/`tao`, окон консоли или таймаутов подпроцесса.
- **Нет `read_session`**: куки (`remixsid`, опционально `p`, `l`, `remixnsid`) подставляются самим плеером только в запросы к `login.vk.ru/?act=web_token`, а короткоживущий `access` токен передаётся через `secrets.set` и подставляется плеером только в `web.api.vk.ru`.
- **Чистый Wasm без импортов**: CI проверяет отсутствие секции `Import` и упаковывает архив формата `HAMP\x01` (`dejid9.vk-music-0.3.0.hamp`).
- **Проверка перемотки через `http.probe_audio`**: при включении экспериментальной настройки `seekable-streams` плагин проверяет URL через `http.probe_audio` перед выдачей потока без `sequential: true`.
- **Все исправления из 0.2.x**: честные сердечки по составу «Моей музыки», защита собственных плейлистов от удаления, отсутствие лишних подвкладок на Главной, детерминированный `mp3`, кэширование `vk_uid` и `my_tracks` в `storage` (`area: "cache"`).

## Что нужно будет проверить после выхода `honeyamp 0.5.0`

1. Подтянуть изменения `archhaze24/honeyamp` в `dejid9/honeyamp` и пересобрать Windows-версию плеера.
2. Сверить финальный формат `plugin.json` и вызовов (`http.request`, `session`, `secrets.*`, `http.probe_audio`) с итоговым кодом в `main`.
3. Проверить, принимает ли `web.api.vk.ru` запросы только с `access_token` без `Cookie` (сейчас черновик позволяет привязать каждое поле `session` к одному хосту — `login.vk.ru`).
4. Переключить упаковку в CI обратно на `honeyamp-plugins --example pack` (для прохождения `Manifest::parse`).

## Лицензия

GPL-3.0-or-later

# Сборка Proteus TUI

Клиент собирается из исходников Rust. OpenTUI связывается статически.
Для загрузки библиотеки нужен Python 3 со стандартной библиотекой. На Linux
для отрисовки текста используется FreeType. При сборке пригодятся
`pkg-config` и заголовки FreeType. Для плавной прокрутки в Kitty установите
`fc-match` из Fontconfig и семейство DejaVu Sans Mono. Клиент ищет четыре
начертания один раз и рисует только область сообщений во время движения.
Для редких символов клиент загружает резервные шрифты по мере необходимости.

## Локальная сборка

Понадобятся Rust, компилятор C/C++ и Git. Версия Rust исходного проекта
закреплена в `rust-toolchain.toml`. Для сборки из корня репозитория выполните

```sh
cd packages/cli-rs
python3 -B script/opentui_native.py
cargo build --locked -p proteus-tui
```

Команды Cargo запускайте именно в `packages/cli-rs`, чтобы применялся
файл `.cargo/config.toml`. Собранная программа находится в
`target/debug/proteus-tui`, если переменная `CARGO_TARGET_DIR` не задана.
Проверить её можно командой `target/debug/proteus-tui --version`.

Для поставки соберите `cargo build --locked --release -p proteus-tui`.
Поместите `target/release/proteus-tui` рядом с основным `proteus`.
Включите в материалы поставки [лицензию исходного проекта](../../LICENSE),
лицензии ресурсов и каталог `.opentui/v0.9.15/host/licenses` с уведомлениями
из релиза OpenTUI. На Windows у исполняемых файлов суффикс `.exe`.

## Сборка с ограничением ресурсов и без сети

На Linux сборка проверяется также с Rust 1.100.1 и одним заданием Cargo.
В директории `packages/cli-rs` можно использовать следующие параметры.

```sh
export RUSTUP_TOOLCHAIN=1.100.1
export CARGO_BUILD_JOBS=1 CARGO_INCREMENTAL=0
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
python3 -B script/opentui_native.py --archive /path/to/opentui-native-v0.9.15-linux-x64.zip
cargo build --offline --locked -p proteus-tui
cargo test --offline --locked -p proteus-tui
cargo test --offline --locked -p opencode-ui -p opencode-tui -p opencode-plugin --lib
cargo test --offline --locked -p opencode-local --test all
cargo test --offline --locked -p opencode-tui --test all -- middle_scroll:: turn_footer:: tools::
```

Для работы без сети заранее заполните кэш Cargo, в том числе закреплённые
Git-зависимости. В режиме по умолчанию скрипт загружает архив из
[релиза OpenTUI 0.9.15](https://github.com/anomalyco/opentui/releases/tag/v0.9.15).
Архив проверяется по SHA-256, заголовочный файл по контрольному значению
из исходного проекта. Скрипт извлекает только статическую библиотеку,
заголовок и лицензии. Повторный запуск сверяет файлы и не заменяет другую
установку. Для иной цели укажите `--target` и присвойте выведенный путь
переменной `OPENTUI_LIB_DIR` перед сборкой Cargo для этой цели.

## Подключение

[Точка входа](crates/cli/src/main.rs) требует адрес адаптера на `127.0.0.1`
через `--server` и одноразовый пароль в окружении процесса. Эти параметры
формирует команда `proteus tui`. Пароль убирается из окружения до запуска
потоков интерфейса. Выбор проекта и открытие чата через `--session` проверяет
адаптер Core. При отсутствии запрошенного чата запуск завершается с ошибкой.
Вкладки и параметры интерфейса сохраняются в отдельном каталоге Proteus.

Команда `proteus tui -c` выбирает последний чат в адаптере Core и передаёт
клиенту его идентификатор. В самом клиенте осталась только проверка
выбранного чата; общий резолвер запуска из OpenCode (создание при
отсутствии ID, fork при запуске, выбор worktree) в Proteus не используется.

Стандартный `opencode_tui::run` запускает оригинальные компоненты
`crates/tui` и `crates/ui`. Данные чата поступают через `crates/api` и
`crates/store`. Разрешения, инструменты, модели и сохранённые чаты остаются
в Core. Загрузка сторонних расширений и запуск другого сервера исключены.
Встроенные обработчики формул и диаграмм работают на Rust.
Для сборки и запуска достаточно нативных инструментов и Python. Тесты
конфигурации используют сохранённые примеры данных и второй процесс Rust.
Проверки экрана работают с локальными записями. Внешние скрипты, Bun и
дерево зависимостей исходного клиента для них не нужны.

## Происхождение

База этой ветки — [anomalyco/opencode v2.5.1](https://github.com/anomalyco/opencode/tree/d98c6c183c72d0f9aa66108721b2a27c04936df2),
коммит `d98c6c183c72d0f9aa66108721b2a27c04936df2`, каталог `packages/cli-rs`.
Точка входа адаптирована из `crates/cli/src/commands/default.rs`.
Проверки архива перенесены из `script/opentui-native.ts`.
Пять встроенных звуков перенесены из `packages/ui/src/assets/audio`
в `assets/audio`, тестовая тема из `packages/tui/src/theme/assets/tokyonight.json`
в `assets/theme`, а контрольные данные для QR из
`packages/util/test/fixtures/qr.json` в `parity/fixtures/qr.json`.
Список исходных имён команд в `parity/fixtures/app-commands.txt` извлечён
из `appCommands` в `packages/tui/src/app.tsx` указанного коммита.
Полная исходная история доступна в ветке `dev`.

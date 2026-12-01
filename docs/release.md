# Публикация Librium

[← К индексу](../README.ru.md) · [Сборка в GitHub Actions](../.github/workflows/release.yml)

| Файл | Платформа |
| --- | --- |
| `Librium-X.Y.Z-arm64.dmg` | macOS, Apple Silicon |
| `Librium-X.Y.Z-arm64.zip` | macOS, Apple Silicon |
| `Librium.X.Y.Z.exe` | Windows x64, системный WebView2 Runtime |

Каждый файл должен быть меньше 40 000 000 байт. Скрипт упаковки проверяет
размер Rust-бинарника и каждого артефакта. Он также проверяет, что EXE собран
со статическим загрузчиком WebView2.

## Подготовка коммита

Обнови версию пакета в `Cargo.toml`, затем пересчитай `Cargo.lock`.
Версия интерфейса и имена дистрибутивов берутся из версии Rust-пакета.

```sh
cargo update -w --offline
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo build --release --locked
python3 scripts/desktop-smoke.py
python3 scripts/export-source.py --check
npm ci
npm run test:ui
```

Для локальной упаковки запусти `python3 scripts/package-native.py`. В Windows
используй `python` и MSVC. На Intel Mac добавь `--arch x64`. По умолчанию
скрипт сохраняет файлы в `dist/vX.Y.Z`.

## Публикация на GitHub

Отправь коммит версии в `main`, создай тег и отправь его.

```sh
git tag -a vX.Y.Z -m 'Librium X.Y.Z'
git push origin vX.Y.Z
gh run watch --repo Daloshka/Librium
```

GitHub Actions собирает Windows x64 через MSVC и macOS ARM64. Релиз
публикуется после успешных сборок и проверок на обеих платформах.

## Подпись и нотаризация macOS

Workflow использует Developer ID, когда заданы все пять секретов.

| Секрет | Содержимое |
| --- | --- |
| `MAC_CERT_P12_BASE64` | Сертификат Developer ID Application с ключом в формате PKCS#12, в Base64 |
| `MAC_CERT_PASSWORD` | Пароль PKCS#12 |
| `APPLE_ID` | Apple ID разработчика |
| `APPLE_APP_SPECIFIC_PASSWORD` | Пароль приложения для Apple ID |
| `APPLE_TEAM_ID` | Team ID |

Сборка импортирует сертификат во временную связку ключей. Скрипт подписывает
бандл, отправляет его в Apple на нотаризацию, прикрепляет билет, затем
упаковывает ZIP и DMG. DMG подписывается и нотаризуется отдельно. При
отсутствии полного набора секретов GitHub Actions выпускает ad-hoc сборку.

Для проверки скачанного приложения используй `codesign --verify --deep --strict`
и `spctl --assess --type exec -vv`. Для нотариальной сборки проверь билет
командой `xcrun stapler validate`. Проверить Windows-подпись можно через
`Get-AuthenticodeSignature`.

## Homebrew и Scoop

После публикации обнови версию и SHA-256 в соответствующих репозиториях.

```sh
git clone https://github.com/Daloshka/homebrew-tap
git clone https://github.com/Daloshka/scoop-bucket
(cd homebrew-tap && ./update.sh X.Y.Z)
(cd scoop-bucket && ./update.sh X.Y.Z)
```

Проверь diff в каждом репозитории и опубликуй изменения. Если файлы версии
уже используются пакетными менеджерами, выпуск исправления делай под новым
тегом, чтобы существующие SHA-256 оставались действительными.

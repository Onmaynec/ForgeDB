# Сайт ForgeDB

[На русском](https://onmaynec.github.io/ForgeDB/) · [In English](https://onmaynec.github.io/ForgeDB/en/) · [Публикации](https://github.com/Onmaynec/ForgeDB/actions/workflows/pages.yml)

## Локальный запуск

Из корня репозитория запустите команды с Node.js 22 или новее и Python 3.
Установка пакетов npm не требуется.

```sh
node site/build.mjs
node site/check.mjs
python -m http.server 8080 --bind 127.0.0.1 --directory site/dist
```

Откройте [локальную страницу](http://127.0.0.1:8080/) или [английскую версию](http://127.0.0.1:8080/en/).
После правок заново запустите сборку. Содержимое `site/dist` и `site/previews` в Git не добавляется.

## Где вносить изменения

- `build.mjs` формирует обе страницы и карту сайта. В `sections.mjs` находятся разделы и поисковые термины. Вызов `t(ru, en)` выбирает текст для языка страницы.
- В `examples.mjs` хранятся команды и примеры. Для локальной проверки другой выпущенной версии задайте переменную `FORGEDB_RELEASE` в формате `v1.10.0`.
- `assets/style.css` задаёт оформление и адаптивную вёрстку. `assets/app.js` отвечает за меню, поиск, переключение примеров и демонстрацию PITR. Демо показывает ожидаемый результат и не выполняет команды на устройстве посетителя.
- В `assets` находятся локальные шрифты Inter и их [лицензия](assets/Inter-LICENSE.txt). Графика платы и значки собраны в `board.mjs` и `icons.mjs`.

## Проверки и публикация

В pull request процесс [ForgeDB Pages](../.github/workflows/pages.yml) собирает обе страницы и запускает проверки. Файл `site/browser-check.mjs` проверяет интерфейс в Chrome и создаёт карточку для социальных сетей. Снимки доступны в артефакте `site-previews`. Для локального запуска можно задать путь к Chrome через `CHROME`.

В Linux `site/test-examples.mjs` запускает пример Rust и проверяет FQL и все три точки PITR. Ему нужны Cargo, Git и CLI соответствующей версии в PATH. Отдельное задание Windows запускает фрагмент PowerShell из той же сборки.

После слияния изменений сайта в `main` или успешного выпуска стабильной версии процесс берёт опубликованный тег из GitHub Releases. Только после проверок в Pages отправляется `site/dist`. Для ручного обновления запустите ForgeDB Pages из `main` через Run workflow.

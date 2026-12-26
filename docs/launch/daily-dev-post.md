# daily.dev launch kit for SquishDB v0.5.0-alpha.3

Everything in this file was written for `v0.5.0-alpha.3`, and its numbers were measured on that release. The PNG files in `docs/assets/` now show `main` after `v0.6.0-alpha.1`, at the commit named in each image. Update the text from the [README](../../README.md#benchmarks) before you post it with those images.

## Pre-post checklist

1. Confirm GitHub Pages deployed `https://f1nnd3v.github.io/squishdb/` and `https://f1nnd3v.github.io/squishdb/assets/social-preview.png` returns HTTP 200.
2. Upload `docs/assets/social-preview.png` (1280x640 px, 174 KB) in GitHub repository Settings -> General -> Social preview.
3. Confirm the `v0.5.0-alpha.3` GitHub Release finished building the Linux, macOS, and Windows archives.

## Visual assets (PNG, ready for daily.dev upload)

- Cover image (1280x640 px, PNG, < 200 KB): `docs/assets/social-preview.png`
- Storage benchmark chart (1520x1000 px, 2x PNG): `docs/assets/storage-comparison.png`
- Query speed and throughput chart (1520x750 px, 2x PNG): `docs/assets/speed-comparison.png`

## Recommended Squads and tags

- Squads: Rust, Open Source, Databases, Backend, Show and Tell (daily.dev lets you post to your profile plus up to 3 Squads).
- Tags: `rust`, `database`, `sql`, `sqlite`, `opensource`, `compression`

---

## Option A: Native Squad post (English, free-form Markdown)

### Title (pick one)

- `I built a single-file embedded SQL database in pure Rust, up to 19.4x smaller than SQLite`
- `SquishDB: a single-file SQL database in pure Rust with 4,096-row PAX columnar pages`
- `How SquishDB stores SQL databases 6x to 19.4x smaller than SQLite in pure Rust`

### Cover image

Upload `docs/assets/social-preview.png`.

### Body (copy and paste everything below)

```markdown
I have been building **SquishDB**, an open-source (MIT), single-file embedded SQL database written in pure Rust (`v0.5.0-alpha.3`, 3 crate dependencies, no C toolchain).

It stores tables in 4,096-row PAX columnar pages and selects the smallest lossless codec per column on each page. Every integer, IEEE-754 float, string, and blob round-trips bit for bit.

### Measured results against vacuumed SQLite and Parquet (Zstd L9)

On our synthetic relational benchmark suite (1 MB = 1,048,576 bytes, balanced profile):

| Dataset | SQLite (vacuumed) | Parquet (Zstd L9) | SquishDB | vs SQLite |
|---|---:|---:|---:|---:|
| IoT sensors, clustered (150k rows) | 7.82 MB | 1.57 MB | 0.40 MB | 19.4x smaller |
| JSON telemetry logs (80k rows) | 14.81 MB | 1.47 MB | 1.05 MB | 14.1x smaller |
| E-commerce orders (100k rows) | 9.21 MB | 1.90 MB | 1.29 MB | 7.1x smaller |
| Article text (15k rows) | 13.31 MB | 2.46 MB | 2.47 MB | 5.4x smaller |
| High-cardinality UUIDs + floats (40k rows) | 2.93 MB | 1.99 MB | 1.52 MB | 1.9x smaller |
| Random 4 KB blobs (2k rows) | 8.80 MB | 7.85 MB | 7.81 MB | 1.1x smaller (+0.58 B/row) |

Query and write highlights on the same benchmark suite:

- Filtered `GROUP BY` with `COUNT`, `SUM`, and `AVG` over 100k rows ran in `1.66 ms` against `15.68 ms` in SQLite (9.47x faster, with SquishDB using its parallel worker pool while SQLite ran single-threaded).
- 200 random UUID lookups over 40k rows ran in `12.33 ms` against `13.95 ms` in SQLite, with a `948 KB` compressed B-tree index instead of `1,752 KB`.
- Bulk PAX load with parallel checkpoint reached `2,279,743 rows/s` (single-row fsynced commits are disk-bound at `1,260 rows/s`, and 1,000-row fsynced batches hit `464,071 rows/s`).

### How it works

1. **4,096-row PAX-v4 pages.** Each page holds a CRC32-verified header followed by independent column chunks. Queries only read and decompress the columns they touch.
2. **Per-column lossless codecs.** Integers pick the smallest of Constant, FOR + Bitpack, Delta + ZigZag + Bitpack, Delta + Varint, RLE, Dictionary + Bitpack, or Raw. Floats try `ScaledDecimal` verified bit-for-bit with `.to_bits()` (turning values like `21.57` into delta-coded integers) and fall back to 8-lane ByteShuffle. Strings use sorted front-coded dictionaries when cardinality allows. Each chunk then passes through Brotli, or stays raw when compression does not shrink it.
3. **Direct SQLite 3 migration without `libsqlite3`.** `squishdb migrate` parses SQLite table B-trees, `WITHOUT ROWID` indexes, overflow chains, and `-wal` files in pure Rust.
4. **Bindings and concurrency.** Ships a ~3 MB CLI binary (~1.5 MB compressed download), a C ABI shared library, JSON-RPC stdio mode, bindings for Python, TypeScript/Node, Java, C#, Go, and C/C++, plus cross-process Snapshot Isolation MVCC.

### Try it on a copy of your own SQLite file

Install or upgrade the prebuilt CLI in one command (SHA-256 verified), or install with Cargo:

```bash
# Linux and macOS
curl -fsSL https://f1nnd3v.github.io/squishdb/install.sh | sh

# Windows (PowerShell)
irm https://f1nnd3v.github.io/squishdb/install.ps1 | iex

squishdb migrate copy.sqlite copy.sqdb
squishdb stats copy.sqdb
```

### Trade-offs (Alpha)

SquishDB is not a drop-in replacement for SQLite or DuckDB.

- Point updates and deletes mark slots deleted and append replacement rows until `VACUUM`, so heavy random-update OLTP belongs in SQLite.
- `sync_wal` is off by default for throughput; turn it on if you need every commit fsynced to disk.
- Triggers, views, FTS, JSON SQL functions, and recursive CTEs are not implemented.
- File locks are local-disk only (`flock` / `LockFileEx`), and the project has not gone through multi-day fuzzing or kernel power-loss fault injection yet.

### Links

- Deep-dive article on the format and codecs: https://f1nnd3v.github.io/squishdb/how-it-works.html
- Project page and quick start: https://f1nnd3v.github.io/squishdb/
- Source code and benchmarks (MIT): https://github.com/F1nnD3v/squishdb
- Build the release with Cargo: `cargo install --git https://github.com/F1nnD3v/squishdb --tag v0.5.0-alpha.3 squishdb`
- Prebuilt binaries: https://github.com/F1nnD3v/squishdb/releases

If you test `squishdb migrate` on a real dataset and hit a weak ratio or a bug, let me know what schema you ran it on.
```

*(Optional: attach `docs/assets/storage-comparison.png` and `docs/assets/speed-comparison.png` inside the post body right under the benchmark table.)*

---

## Option B: Share a link post (English)

Use the **Share a link** tab in the daily.dev composer so daily.dev automatically pulls the `1280x640` Open Graph card from the article.

- **URL:** `https://f1nnd3v.github.io/squishdb/how-it-works.html`
- **Short Squad note (copy and paste):**

```markdown
I wrote a breakdown of how SquishDB, a single-file embedded SQL database in pure Rust, cuts 150,000 IoT rows from 7.82 MB in vacuumed SQLite down to 0.40 MB (2.8 bytes/row) while keeping every value bit-exact.

The post walks through where bytes go in 4 KB SQLite leaf pages, 4,096-row PAX column chunks, bit-exact `ScaledDecimal` float encoding, reading SQLite B-trees and WAL files without `libsqlite3`, and the trade-offs where SQLite or DuckDB still win.

Repo (MIT): https://github.com/F1nnD3v/squishdb
```

---

## Option C: Post nativo para Squads em Português

### Título

`Criei uma base de dados SQL embutida num único ficheiro em Rust puro, até 19.4x mais pequena que SQLite`

### Imagem de capa

Carregar `docs/assets/social-preview.png`.

### Texto (copiar e colar)

```markdown
Tenho estado a construir a **SquishDB**, uma base de dados SQL embutida num único ficheiro, open source (MIT) e escrita em Rust puro (`v0.5.0-alpha.3`, 3 dependências de crates, sem toolchain C).

A ideia é guardar linhas em páginas colunares PAX de 4,096 linhas e escolher automaticamente o codec sem perdas mais pequeno para cada coluna em cada página. Inteiros, floats IEEE-754, texto e blobs voltam sempre iguais bit a bit.

### Resultados medidos frente a SQLite (vacuumed) e Parquet (Zstd L9)

Nos benchmarks sintéticos do repositório (1 MB = 1,048,576 bytes, perfil balanced):

| Dataset | SQLite (vacuumed) | Parquet (Zstd L9) | SquishDB | vs SQLite |
|---|---:|---:|---:|---:|
| Sensores IoT, clustered (150k linhas) | 7.82 MB | 1.57 MB | 0.40 MB | 19.4x menor |
| Logs JSON de telemetria (80k linhas) | 14.81 MB | 1.47 MB | 1.05 MB | 14.1x menor |
| Encomendas e-commerce (100k linhas) | 9.21 MB | 1.90 MB | 1.29 MB | 7.1x menor |
| Artigos de texto (15k linhas) | 13.31 MB | 2.46 MB | 2.47 MB | 5.4x menor |
| UUIDs + floats (40k linhas) | 2.93 MB | 1.99 MB | 1.52 MB | 1.9x menor |
| Blobs aleatórios de 4 KB (2k linhas) | 8.80 MB | 7.85 MB | 7.81 MB | 1.1x menor (+0.58 B/linha) |

Outros números medidos na mesma suite:

- `GROUP BY` filtrado com `COUNT`, `SUM` e `AVG` em 100k linhas levou `1.66 ms` contra `15.68 ms` no SQLite (9.47x mais rápido, com pool paralela na SquishDB e 1 thread no SQLite).
- 200 lookups aleatórios de UUIDs em 40k linhas levaram `12.33 ms` contra `13.95 ms` no SQLite, com índice B-tree comprimido de `948 KB` em vez de `1,752 KB`.
- Carga bulk PAX com checkpoint paralelo chegou a `2,279,743 linhas/s` (commits de 1 linha com fsync ficam limitados ao disco em `1,260 linhas/s`, e lotes de 1,000 linhas com fsync chegam a `464,071 linhas/s`).

### Como funciona por dentro

- **Páginas PAX-v4 de 4,096 linhas.** Cada coluna fica num chunk independente verificado por CRC32. Uma query só lê e descomprime as colunas que precisa.
- **Codecs por coluna sem perdas.** Inteiros escolhem entre Constant, FOR + Bitpack, Delta + ZigZag + Bitpack, Delta + Varint, RLE, Dictionary + Bitpack ou Raw. Floats testam `ScaledDecimal` verificado bit a bit com `.to_bits()` e usam ByteShuffle de 8 lanes como alternativa. Strings repetidas usam dicionários ordenados com front coding.
- **Migração direta de SQLite sem `libsqlite3`.** O comando `squishdb migrate` lê diretamente páginas B-tree, tabelas `WITHOUT ROWID`, overflow e ficheiros `-wal` do SQLite em Rust puro.
- **Bindings e concorrência.** Binário CLI de ~3 MB (~1.5 MB comprimido), biblioteca C ABI, modo JSON-RPC, bindings para Python, TypeScript/Node, Java, C#, Go e C/C++, e MVCC com Snapshot Isolation entre processos.

### Testar numa cópia de um ficheiro SQLite

```bash
# Linux e macOS (instala ou atualiza com verificação SHA-256)
curl -fsSL https://f1nnd3v.github.io/squishdb/install.sh | sh

# Windows (PowerShell)
irm https://f1nnd3v.github.io/squishdb/install.ps1 | iex

squishdb migrate copia.sqlite copia.sqdb
squishdb stats copia.sqdb
```

Também existem binários pré-compilados para Linux, macOS e Windows nas GitHub Releases.

### Limitações atuais (Alpha)

- Updates e deletes pontuais deixam slots mortos até correr `VACUUM`. Para OLTP com muitos updates aleatórios, o SQLite continua a ser a escolha certa.
- O `sync_wal` vem desligado por defeito. Ativa-o se precisares de fsync em cada commit.
- Ainda não implementa triggers, views, FTS, funções JSON em SQL nem CTEs recursivas.

### Links

- Artigo técnico sobre o formato e os codecs: https://f1nnd3v.github.io/squishdb/how-it-works.html
- Site do projeto: https://f1nnd3v.github.io/squishdb/
- Repositório GitHub (MIT): https://github.com/F1nnD3v/squishdb
- Compilar a versão com Cargo: `cargo install --git https://github.com/F1nnD3v/squishdb --tag v0.5.0-alpha.3 squishdb`
- Binários pré-compilados: https://github.com/F1nnD3v/squishdb/releases

Feedback técnico e testes em datasets reais são bem-vindos.
```

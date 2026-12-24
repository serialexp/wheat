# Checkout batching, 10,000 files

The checkout part of `docs/design/apfs-checkout-add-batching.md`, before and after, on
2026-12-24. `scripts/wheat-checkout-release-bench` runs `wheat switch` in release mode on
10,000 regular files of 129 bytes, each in its own directory. *Create* checks them out into
a workspace that has none of them, *replace* changes the content of every one. Each pair
starts from an equivalent new fixture, and every run is checked afterwards by reopening
the workspace.

Times are medians of three runs without any instrumentation. Counts come from one separate
run of each kind, with a library that counts the calls the process makes; no call failed.
All samples are in `10000-files.tsv`.

## macOS, Apple silicon, internal APFS, 256 descriptors

| | create before | create after | replace before | replace after |
| --- | ---: | ---: | ---: | ---: |
| time | 35.65 s | 5.28 s | 33.24 s | 7.57 s |
| `F_FULLFSYNC` | 10,094 | 133 | 10,094 | 133 |
| plain `fsync`, files | 3 | 10,003 | 3 | 10,003 |
| `fsync`, directories | 20,138 | 10,178 | 10,138 | 10,178 |
| peak memory | 47.4 MB | 47.9 MB | 52.3 MB | 52.5 MB |

There are 40 batches, so 120 of the 133 full flushes are the three per batch the design
forecast. The rest belong to the operation as a whole.

## Linux x86_64, ext4, 1,024 descriptors

| | create before | create after | replace before | replace after |
| --- | ---: | ---: | ---: | ---: |
| time | 54.38 s | 2.93 s | 3.28 s | 3.40 s |
| `syncfs` | 40 | 40 | 40 | 40 |
| `fdatasync` | 42 | 41 | 42 | 41 |
| `fsync`, files | 7 | 7 | 7 | 7 |
| `fsync`, directories | 20,097 | 10,177 | 10,097 | 10,177 |
| peak memory | 66.0 MB | 69.9 MB | 74.6 MB | 73.5 MB |

Create is faster because a directory that receives many new directories is synced once per
batch instead of once for each. Replace makes two more directory syncs per batch. Its runs
overlap (3.12 to 3.41 s before, 3.38 to 3.56 s after), so these samples show no clear
difference and can't exclude one of a few percent.

The Linux machine was busy with other work (load 30 to 60), so rely on its counts more
than on its times. An earlier set for the same "before" binary took 21.5 to 46.3 s to
create. The Mac had a load of 3 at the start and 16 at the end.

## What was compared

Both sides contain D7. Before is `51ee7e1`; after is the same tree with the checkout
batching, built before it was committed. Rust 1.99.1, `--release --locked`, `wheat-cli`.
After the measurement, a review led to one change in the measured code: a batch now
remembers the links it synced instead of their parent directories. The times were not
taken again. The counts were, on Linux, for 10,000 files in the same layout: before and
after that change, `strace -c` shows the same 10,192 `fsync` calls for create and 10,188
for replace, with 40 `syncfs` and 41 `fdatasync` for each.

| SHA-256 of `wheat` | before | after |
| --- | --- | --- |
| macOS | `a3f48986f3269cef841d6b451ef04f4c63be873cd978a069e6aa2c6e98adb94e` | `713fbc520a3881ae77e708bb939ab0809e8be153966e6f3d35c215571742eb8c` |
| Linux | `f6662acf11764d2ec6aeaeac446e7c8e3970b56d151567472cafdd6e535d0378` | `782b5f290060824539fe76c3a79b1f434b75a846d1975945dd725c3dd50b5f3b` |

Not measured: peak open descriptors, allocations, batch sizes and why a batch ended, and
SQLite's own syncs by kind.

# rust-pase

Native 64-bit Rust (`Axum 0.8` + `Tokio` + direct Db2 for i SQL CLI `libdb400.a` + direct ILE/OPM `*PGM` `_PGMCALL` & `*SRVPGM` `_ILELOADX`/`_ILESYMX`/`_ILECALLX`) on IBM i PASE (`powerpc64-ibm-aix`), with zero SQL stored procedures, zero ODBC/JDBC drivers, and zero root authority required on IBM i.

## Quick Start (Prebuilt Binary on IBM i / pub400)

Download the latest standalone binary tarball from [Releases](https://github.com/kraudy/rust-pase/releases) — **zero Rust, zero GCC, and zero `/QOpenSys/pkgs` runtime libraries required** (links only IBM i base OS archives: `libc.a`, `libpthreads.a`, `libiconv.a`, `libbsd.a`, `libdb400.a`):

```sh
gzip -dc rust-pase-v0.1.0-ibmi-pase-powerpc64.tar.gz | tar xf -
cd rust-pase-v0.1.0-ibmi-pase-powerpc64
APP_LIB=MYLIB BIND_ADDR=127.0.0.1:10022 ./run.sh
```

Test immediately (zero table/PGM setup required for health, Db2, and worker info):

```sh
curl http://127.0.0.1:10022/health
curl http://127.0.0.1:10022/db/sysinfo
curl http://127.0.0.1:10022/pgm/info
```

*(Optionally compile the demo table & RPGLE programs in `ibmi/` via MasterCompiler and `build.yaml` to exercise the `/items` CRUD + `/quote` / `/srvquote` ILE endpoints.)*

### Automated GitHub Releases

`.github/workflows/release.yml` cross-compiles on `ubuntu-latest` on every `v*` tag push and (when `IBMI_HOSTNAME`, `IBMI_USERNAME`, `IBMI_SSH_PORT`, `IBMI_SSH_KEY`, and `IBMI_SSH_KNOWN_HOSTS` secrets are configured) uses [MasterCompiler](https://github.com/kraudy/MasterCompiler) `--pase` with `--strict-host-key` to natively link, verify standalone XCOFF64 imports, and publish `rust-pase-<tag>-ibmi-pase-powerpc64.tar.gz` alongside the link-ready bundle and `THIRD_PARTY_LICENSES.txt`. Set up a dedicated CI SSH key once with `java -jar MasterCompiler.jar --setup-ssh-key --ssh-key ~/.ssh/mc_ci_ed25519` and capture the host key with `ssh-keyscan -p <port> <host>`.

## Architecture

1. **Split Linux Cross-Compile + Native PASE Link (`cross/`, `pase/link-on-ibmi.sh`)**
   - Cross-compiles Rust crates + `std`/`panic_abort` from source on Linux for `powerpc64-ibm-aix` (Tier 3 XCOFF64 big-endian) using a non-destructive local `target/rust-src-<hash>/library` tree (`__CARGO_TESTS_ONLY_SRC_ROOT`) that patches only `compiler-builtins/src/macros.rs` (excluding `target_os = "aix"` from weak linkage to avoid PASE `ld` 0711-407). Works with both `rustup +nightly` and system `rustc` + `RUSTC_BOOTSTRAP=1` (verified on Arch Linux `rustc 1.99.1` + `rust-src`).
   - `cross/rust-linker.sh` stages `.rcgu.o`, `.rlib`, `-bE:`/`-bI:` files, and `@response` files into `target/bundle.tar.gz` before Cargo deletes its temp directory.
   - `pase/link-on-ibmi.sh` compiles thread-safe 64-bit `paseat.o` on IBM i PASE with GCC (`-pthread -D_THREAD_SAFE`, using native `/usr/include/iconv.h` and verified against global `errno`), rewrites `link.args` safely without word-splitting, statically embeds `paseat.o` + `libgcc_eh.a` + `libgcc.a` + `crtcxa.o`, sets a neutral `-blibpath:/QOpenSys/usr/lib:/usr/lib:/lib`, and links natively with `/QOpenSys/usr/bin/ld -b64 -s -bbigtoc` into a single relocatable executable.

2. **PASE POSIX Shim + Native `iconv` + ILE Bridge (`pase/paseat.c`, `src/pase.rs`)**
   - Emulates directory-relative `*at()` syscalls (`openat`, `fstatat`, `unlinkat`, `mkdirat`, `renameat`, etc.) using a bounded 256-slot `dir_cache` (`opendir`/`openat`/`openat64`, never evicting live open directories) with immediate removal on `closedir()` — bounded RAM, zero unbounded path leaks, and **no** `fchdir()` global CWD mutation.
   - Enforces `O_NOFOLLOW` (`ELOOP`) and `O_DIRECTORY` (`ENOTDIR`) in `open_at_impl` (required by Rust `std::fs::remove_dir_all` because IBM i PASE `open()` ignores `O_DIRECTORY` on regular files).
   - Explicit PPC64 big-endian variadic `fcntl` dispatch (`F_DUPFD_CLOEXEC`, `F_DUP2FD`, `F_SETOWN`, `F_CLOSEM`, `F_GET*`, `F_SET*`, `F_*LK*`).
   - Translates `read()` on a directory fd from `EOPNOTSUPP` to `EISDIR`.
   - Native PASE `libiconv` (`pase_ccsid_convert`) with a bounded 4-slot LRU descriptor cache (avoids repeated NLS table loads per conversion) between UTF-8 (1208) and the active job CCSID (`Qp2jobCCSID()`), with `E2BIG` buffer growth.
   - Direct MI `_RSLOBJ2` + `_PGMCALL` (`pase_qcmdexc` up to 32,702 EBCDIC bytes as `PACKED(15,5)`, and generic `pase_pgmcall` up to 32 by-reference params) and direct `*SRVPGM` procedure calls (`pase_srvpgm_call` via `_RSLOBJ2(RSLOBJ_TS_SRVPGM)` + `_ILELOADX` + `_ILESYMX` + `_ILECALLX`, supporting by-reference `ARG_MEMPTR`, by-value `ARG_INT32`/`ARG_INT64`/`ARG_FLOAT64`, and scalar/packed/aggregate return values) using 16-byte aligned `ILEpointer` and a zero-malloc stack-aligned `ILEarglist` fast path.

3. **Direct Db2 for i SQL CLI Pool (`src/db.rs`)**
   - Links directly against `/QOpenSys/usr/lib/libdb400.a(shr_64.o)` with verified IBM i 7.5 `sqlcli.h` 64-bit PASE ABI (`SQLINTEGER` / handles = `i32`, `SQL_BIGINT = 19`, `SQL_ATTR_SERVER_MODE = 10004`, `SQL_ATTR_UTF8 = 10032`, `SQL_ATTR_OUTPUT_NTS = SQL_FALSE` for exact byte lengths across multi-chunk `SQLGetData` `01004` reads).
   - Encapsulates IBM i parameter-binding rules inside `BoundParam` (non-null dummy buffer for `NULL` to avoid `HY009`, `SQL_NTS` over a 1-byte NUL buffer for empty strings) and returns a compact row matrix (`QueryResult` stores column names once, reuses one scratch buffer per query, caps rows at 10,000 and cells at 1 MiB).
   - Dedicated OS worker threads (`2..=4`), each pinned 1:1 to a `SQLHDBC` connected to `*LOCAL`, behind a bounded `JobQueue` (`128`), with `SQLError` diagnostics and clean `Drop`.

4. **Isolated Single-Threaded `--pgm-worker` Pool (`src/pgm_worker.rs`, `src/main.rs`)**
   - Line 1 of `main()` checks `--pgm-worker` before Tokio starts any threads, isolates IPC FDs (`pase_isolate_stdio`, redirecting fd 1 to stderr so ILE output cannot corrupt framing), sets `CHGJOB INQMSGRPY(*DFT)`, and serves length-prefixed JSON (`u32-BE`, 4 MiB cap) using reusable IPC buffers that shrink back after large frames.
   - Single-mutex `PoolState` with cancel-safe RAII guards tracks idle/in-flight/pending workers, enforces end-to-end timeouts, respawns crashed workers without retrying side-effecting calls, and drains active workers cleanly on shutdown.
   - Supports `CHAR(N)`, `VARCHAR(N)` (2- or 4-byte BE prefix), `INT(10)`, `PACKED(D,S)` BCD, and raw hex IN/OUT/INOUT parameters.

## Reusing `rust-pase` as a Library & Cross-Compile Toolchain

Downstream Rust projects targeting IBM i PASE can depend on `rust-pase` with `default-features = false` (no Axum pulled in) and call `rust_pase::init_or_run_worker()` on line 1 of `main()` before creating a Tokio runtime:

```toml
[dependencies]
rust-pase = { git = "https://github.com/kraudy/rust-pase", default-features = false }
```

Cross-compile any downstream binary using the parameterized scripts (defaults remain `ibmi-axum-app` with `db400=1`):

```bash
../rust-pase/cross/build-bundle.sh \
  --project-dir /path/to/your-app \
  --bin your-bin \
  --features your-features \
  --link-db400 1 \
  --out /path/to/your-app/target/your-bin-bundle.tar.gz
```

On IBM i PASE, `pase/link-on-ibmi.sh` reads `link.env` (`DEFAULT_BIN_NAME`, `DEFAULT_LINK_DB400`) embedded in the bundle (overridable via `BIN_NAME`, `APP_HOME`, `LINK_DB400`).

## Build & Verify

### 1. Host unit tests & Linux cross-compile

```bash
cargo test
./cross/build-bundle.sh
# Produces target/bundle.tar.gz
```

### 2. IBM i test table, `*PGM` & `*SRVPGM` (`ibmi/`, `build.yaml`)

Compile `MYLIB.RSTITEM` (SQL table), `MYLIB/RSTECHO` (ILE RPGLE echo `*PGM`), `MYLIB/RSTPRICE` (ILE RPGLE pricing `*PGM`), and `MYLIB/RSTCALC` (ILE RPGLE `*MODULE` + `*SRVPGM` exporting `CALC_NET_CENTS` and `QUOTE_ITEM`) on IBM i using MasterCompiler and `build.yaml`.

### 3. Native link, self-test & live HTTP CRUD + ILE test on IBM i PASE

Upload `target/bundle.tar.gz`, `pase/link-on-ibmi.sh`, and `pase/live-test.sh` to `$HOME/ibmi-axum-app` and run inside PASE `/QOpenSys/usr/bin/sh`:

```sh
/QOpenSys/usr/bin/sh $HOME/ibmi-axum-app/link-on-ibmi.sh $HOME/ibmi-axum-app/bundle.tar.gz
export QIBM_MULTI_THREADED=Y QIBM_USE_DESCRIPTOR_STDIO=Y XPG_SUS_ENV=ON PASE_STDIO_ISATTY=N APP_LIB=MYLIB
$HOME/ibmi-axum-app/ibmi-axum-app --self-test
/QOpenSys/usr/bin/sh $HOME/ibmi-axum-app/live-test.sh
```

### Verified Results (`pub400.com`, IBM i 7.5, GCC 6.3.0, CCSID 273)

- `posix_shims`: `read_dir`, `fstatat64`, `read(dir) -> EISDIR`, `Command::spawn` (`F_DUPFD_CLOEXEC`), nested `remove_dir_all` (`O_DIRECTORY` + `O_NOFOLLOW`) — **PASS**
- `iconv_ccsid`: UTF-8 ↔ CCSID 273 roundtrip (`[]{}#$@ äöüÄÖÜß`), forced `E2BIG` buffer growth (initial capacity 4 bytes → 1440 bytes in both directions), `EILSEQ` rejection of unrepresentable UTF-8 — **PASS**
- `db2_sql_cli`: `ENV_SYS_INFO` (`PUB400`, IBM i 7.5), parameterized `VARCHAR`, `INTEGER`, `BIGINT`, `NULL`, empty string `""`, and 2500-byte multi-chunk `SQLGetData` (`01004`) — **PASS**
- `pgm_worker_ile`: isolated worker process, `CHGLIBL`, direct `_PGMCALL` to `<APP_LIB>/RSTECHO` (`CHAR(20)`, `VARCHAR(80)`, `INT(10)`, `PACKED(9:2)`), and direct `*SRVPGM` `_ILECALLX` to `<APP_LIB>/RSTCALC` (`CALC_NET_CENTS` by-value + `QUOTE_ITEM` by-reference) — **PASS**
- `axum_http_mio`: 10 sequential GETs + 8 concurrent GETs (`/health`, `/db/ping`, `/pgm/info`) + `POST /pgm/echo` over real loopback TCP — **PASS**
- `live-test.sh` (live background server on `127.0.0.1:18082` queried externally via `curl`): `GET /health`, `GET /db/sysinfo`, `POST /items` (`201`), `GET /items/{id}` (`200`), `PUT /items/{id}` (`200`), `GET /items` (`200`), `POST /items/{id}/quote` (Db2 + `*PGM` `RSTPRICE` → `248.40` `BULK10+IVA15`), `POST /items/{id}/srvquote` (Db2 + `*SRVPGM` `RSTCALC(QUOTE_ITEM, CALC_NET_CENTS)` → `rc=0`, `248.40`, `net_cents=24840`), `DELETE /items/{id}` (`200`), `GET /items/{id}` (`404`), graceful `SIGTERM` exit 0 within 10s with UTF-8 log — **PASS**

*(Not exercised in automated tests: forced worker crash/respawn, `SIGTERM` mid-request drain, and `*SRVPGM` `Int64`/`Packed`/`Char`/`Varchar` return-value paths — only `Int32` returns were exercised live.)*

### Running as a server

Binds `127.0.0.1:10022` by default (override via `BIND_ADDR` or `PORT`, library via `APP_LIB`, optional initial worker library list via `PGM_LIBL`). Endpoints:
- `GET /health`, `GET /db/ping`, `GET /db/sysinfo`
- `GET /items`, `POST /items`, `GET /items/{id}`, `PUT /items/{id}`, `DELETE /items/{id}`
- `POST /items/{id}/quote` (Db2 read + direct ILE `*PGM` `RSTPRICE`)
- `POST /items/{id}/srvquote` (Db2 read + direct ILE `*SRVPGM` `RSTCALC`)
- `GET /pgm/info`, `POST /pgm/echo`

## Caveats

- `*at()` emulation caches directory paths in `opendir`/`openat`/`openat64`; it does not preserve atomic `*at()` guarantees across concurrent directory renames and returns `ENOSYS` for uncached `dirfd != AT_FDCWD`.
- Emulating `F_DUPFD_CLOEXEC` as `F_DUPFD` + `F_SETFD(FD_CLOEXEC)` has a small non-atomic window against a concurrent `fork()`/`exec()`.
- `pase_ccsid_convert` depends on the converters installed in PASE `libiconv` (`IBM-037`, `IBM-273`, `IBM-284`, `IBM-500`, `IBM-1140`, `UTF-8`, etc.).
- The demo HTTP server (`ibmi-axum-app`) binds `127.0.0.1:10022` and has **no built-in authentication**; place it behind an authenticated reverse proxy / gateway before exposing it beyond loopback.
- `__CARGO_TESTS_ONLY_SRC_ROOT` is an internal Cargo env var; keep `rustc`, `cargo`, and `rust-src` versions aligned.

## License

MIT License — see [LICENSE](LICENSE). Third-party Cargo dependencies retain their respective permissive licenses.

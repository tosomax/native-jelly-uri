# IPK debug senza segreti (workflow `debug-ipk.yml`)

Come produrre un `.ipk` in flavor **debug** su GitHub Actions **senza alcun
segreto** (`SENTRY_AUTH_TOKEN` incluso) e senza variabili del repository
(`NJ_SENTRY_*` / `NJ_POSTHOG_*`), usando il workflow riusabile
`.github/workflows/build-package.yml` tramite il suo unico caller
non-pubblicante, `.github/workflows/debug-ipk.yml`.

## Comando esatto

```bash
gh workflow run debug-ipk.yml --repo tosomax/native-jelly-uri --ref <branch>
```

- `--ref <branch>` seleziona **il codice da buildare** (la punta di quel
  branch). Il file del workflow deve esistere sul branch di default per il
  dispatch via API: su `main` c'è già (PR #2), quindi il comando funziona con
  qualunque `--ref`.
- **Nessun `-f`**: `debug-ipk.yml` non dichiara input in `workflow_dispatch`
  (niente `flavor=`, niente `ref=` come campi). Gli input che contano sono
  fissi nel file e passati a `build-package.yml`; per cambiarli si modifica il
  workflow, non la riga di comando.

Attendere e recuperare il run:

```bash
gh run list --repo tosomax/native-jelly-uri --workflow debug-ipk.yml --limit 3
gh run watch <run-id> --repo tosomax/native-jelly-uri
```

## Input (fissati in `debug-ipk.yml`, passati a `build-package.yml`)

| Input | Valore | Perché |
|---|---|---|
| `ref` | `${{ github.sha }}` | la punta del `--ref` scelto |
| `flavor` | `debug` | app id sviluppatore `com.sostk.nativejelly.debug`: si installa **accanto** allo stable, mai sopra |
| `telemetry` | `none` | nessuna coppia di credenziali compilata nel binario: la build non può inviare nulla. (`production`/`development` falliscono chiusi se manca la rispettiva coppia di variabili.) |
| `sentry-upload` | `false` | salta lo step "Upload debug files to Sentry": `SENTRY_AUTH_TOKEN` non serve. Il validator rifiuta questa combinazione se `telemetry` ≠ `none`. |
| `source-asset` | `false` | salta il bundle sorgente LGPL **e** il suo scan dei valori privati (lo step che in `env:` porta `GPL_SCAN_SENTRY_AUTH_TOKEN`). Ammissibile solo perché qui nulla viene pubblicato/redistribuito (vedi sotto). |
| `homebrew-manifest` | `false` | il manifest Homebrew è solo per `flavor: stable` (il validator lo rifiuta per debug/nightly) |
| `fwcompat` | `true` | check per-binario sui database firmware webosbrew: nessun segreto, ed è l'evidenza che l'ipk si avvia (simboli/DT_NEEDED) da webOS 4.4.2 in su |
| `caches` | `true` | cache Rust/FFmpeg per il turnaround; una build debug non è un taglio di release (che builda senza cache per riproducibilità) |
| `artifact` | `debug-ipk` | nome dell'artifact del run |

Nessun blocco `secrets:` nel caller: in `build-package.yml`
`SENTRY_AUTH_TOKEN` è `required: false` proprio per questo caller. I caller
che pubblicano (`release.yml`, `nightly.yml`) non passano `sentry-upload`
(default `true`) e continuano a fallire senza token: il comportamento
fail-closed di release/nightly non cambia.

## Dove finisce il pacchetto e come si scarica

L'artifact `debug-ipk` è sulla pagina del run (Actions → run →
*Artifacts → debug-ipk*). Contiene:

- `com.sostk.nativejelly.debug_<versione>_arm.ipk` — il pacchetto;
- `build-config.txt` — la configurazione compilata (feature set, `+symbols`, hash telemetria);
- `gates.md` — esito dei gate ELF/packaging eseguiti nella build;
- `ipk-verify.md` — matrice di compatibilità firmware.

Download da riga di comando:

```bash
gh run download <run-id> --repo tosomax/native-jelly-uri \
  --name debug-ipk --dir ./debug-ipk-out
sha256sum ./debug-ipk-out/*.ipk   # checksum locale, per confronto/consegna
```

## È installabile? (verificato)

Sì, come pacchetto sideload per il proprio apparecchio. Run di verifica:
<https://github.com/tosomax/native-jelly-uri/actions/runs/49017889099>
(successo, artifact `debug-ipk` da ~21 MB scaricato e ispezionato). Nota sulla
versione: quel run (2026-12-12, head `00a87c3c`) aveva `pkg/appinfo.json` a
`0.12.0`, quindi l'artifact ispezionato era il `debug_0.12.0`; il nome segue
sempre la versione in `pkg/appinfo.json` **al momento del run** — un run
corrente (appinfo `0.13.0`) produce `com.sostk.nativejelly.debug_0.13.0_arm.ipk`:

- nome `com.sostk.nativejelly.debug_<versione>_arm.ipk` (in quel run:
  `com.sostk.nativejelly.debug_0.12.0_arm.ipk`), layout `ar` valido
  (`debian-binary`, `control.tar.gz`, `data.tar.gz`);
- `control`: `Package: com.sostk.nativejelly.debug`, `Architecture: arm`
  — id distinto dallo stable, quindi convive con l'installazione release;
- gate della pipeline passati: `ci/check-elf.sh` (identità ELF, barriere
  CP15, DT_NEEDED) e `ci/check-package.py` (versioni, layout, descrittori);
- `webosbrew-ipk-verify` + `fwcompat.py`: tutti OK da 4.4.2 a 11.2.0
  (avvio del processo e risoluzione dei simboli; librerie FFmpeg bundle
  incluse con `--shipped pkg`).

L'installazione avviene con la procedura abituale di sideload in modalità
sviluppatore sul proprio TV. Actions non ha un televisore: avvio reale,
rendering e playback di questo binario restano da provare sul device
(`./tests/run.py`), come per ogni altro artefatto CI.

## Cosa NON è coperto (deliberatamente)

- **Homebrew Channel manifest**: assente. `homebrew-manifest: false`; il
  manifest è keyed sullo stable app id e il validator rifiuta
  `homebrew-manifest: true` per flavor diverse da stable. Questo ipk non è
  elencato nel Channel e non deve esserlo (id `.debug`).
- **Release pubblicata**: nessuna. Nessuna GitHub Release, nessun asset
  `ipk.sha256` da flavor stable, nessun aggiornamento automatico: è un
  artifact del run, con la retention di default degli artifact.
- **Firma/pubblicazione**: la pipeline non firma né pubblica il pacchetto;
  è un artefatto di sviluppo da installare a mano sul proprio apparecchio,
  non un pacchetto distribuibile via Channel.
- **Sentry**: nessun upload dei debug file (`.debug` resta sul runner e
  viene scartato; non è nell'artifact). Con `telemetry: none` il binario non
  invia crash report da nessuna parte; un crash di questa build non sarebbe
  comunque simbolicabile a posteriori.
- **Sorgente corrispondente LGPL**: `source-asset: false`, quindi niente
  tarball FFmpeg né bundle sorgente versionato. Corretto finché l'artifact
  resta personale/non ridistribuito; per una redistribuzione pubblica
  servono gli asset sorgente (è il default fail-closed per release/nightly).
- **Evidenza su device**: la matrice firmware prova avvio/risoluzione
  simboli, non playback né rendering (sopra webOS 4.10.0 il playback non è
  mai stato osservato su hardware, come già annotato in `ci.yml`).

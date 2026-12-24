# Acceptance run of a release

One run on one badge, from an empty flash to a badge in daily use, with the files of the release candidate and nothing
else. It comes after the tests of the single issues and does not repeat them: it shows that the parts work together for
the owner of a badge. The endurance runs (part J) are #663's.

**Rules**
- The candidate is one commit. Any repair makes a new candidate: the rows the repair can touch run again, and part J if
  the kernel, a service or the C6 changed.
- **Who:** `bench` runs by itself, `person` needs somebody at the badge, `peer` needs a second MeshCore node on the test
  channel. **Image:** `rel` is the image of the release files. `dev` is `sys-dev-prod` of the same commit: the same apps
  and services, with the console words `key`, `screen` and `fs` that a production image does not have.
- A row passes with evidence: the log line, the picture of the screen, or the words of the person. It fails otherwise,
  also when "it looked fine". A host test is no evidence here.
- A failed row stops the release, unless the owner accepts it in writing and the release notes name it.
- Results go on the release's issue by row number, with the build id. No network names, addresses or serial numbers.

## A. The files (host)

| # | What | Passes when |
|---|---|---|
| A1 | The release tool makes and checks the files of the candidate | every checksum and signature is right with the public half of the key alone; the version is higher than the last release's |
| A2 | Licences and notices | `THIRD_PARTY_NOTICES.txt` is in the release and belongs to this commit |

## B. First installation (`rel`)

| # | Who | What | Passes when |
|---|---|---|---|
| B1 | bench | A badge with other firmware, by the guide only, word for word | Home is on the screen; nothing had to be known that the guide does not say |
| B2 | bench | A badge with an older Lichen, by the guide | the same, and settings and card are as before |
| B3 | bench | The first start, without a card | the C6 gets its firmware by itself: `c6: link up`, then `confirm GOOD written`, and Wi-Fi finds networks; the screen says what happens all the while |
| B4 | bench | `ver`, `boot`, `ps`, `faults`, `mem` | the version of the release, slot `good`, every service up, no fault |

## C. Without a card (`dev`, then B4 with `rel`)

| # | Who | What | Passes when |
|---|---|---|---|
| C1 | bench | Start without a card | Home, Settings, Status and Logs work; Files, Apps and Updater say that there is no card |
| C2 | bench | Wi-Fi from the list, time, brightness, theme, time zone; restart | joined again by itself, the clock is right, every setting kept |
| C3 | person | Put a card in while it runs, take it out while Files is open | it appears and goes, no fault, nothing hangs |

## D. The card and apps (`dev`)

| # | Who | What | Passes when |
|---|---|---|---|
| D1 | bench | A card with files of its own | nothing on it changes unless the owner says so; Files shows them |
| D2 | bench | Prepare an empty card in Settings, Storage | the page warns, asks for the word, works, and the card holds apps after it |
| D3 | bench | Install, start, update and remove an app from a package | the publisher and the rights are asked once, saved data stays with an update, a removed app is gone from Home |
| D4 | person | `rel`: the same with the files of the release, copied to the card with a computer by the guide (#985) | the app is on Home; nothing had to be known that the guide does not say |
| D5 | bench | Two card apps, one after the other from Home; a held Esc; an app that hangs | Home asks before it stops one, comes back at once, and nothing else notices |
| D6 | person | The games and MeshCore for ten minutes | playable, no stutter in MeshCore's lists, sound only if a speaker is there |

## E. Daily use (`dev`; `rel` for the person)

| # | Who | What | Passes when |
|---|---|---|---|
| E1 | bench | Every page of Settings and Status once, both themes | a picture of each, no text cut off, no wrong number |
| E2 | bench | A notice while an app runs, and the list of notices | the banner comes and goes, Enter opens the app that sent it |
| E3 | bench | Files: a long folder, rename, copy, delete, a file of 100 MB | right contents by checksum, the badge answers all the while |
| E4 | bench | A crash of an app and of a service | the app ends with a plain message, the service is back within a second, Logs shows both |
| E5 | person | Every key, both backlights, status LED, dark screen, clock on the idle screen, pocket lock | as `docs/ui-standard.md` says, and nothing flickers |
| E6 | person | Power off and on again, on battery and on USB | off is off, the button starts it, the next start finds the card closed |

## F. Network (`sys-dev-net` of the same commit)

| # | Who | What | Passes when |
|---|---|---|---|
| F1 | bench | IPv4 only, IPv6 only, both; name lookup, TCP and UDP each way | all three work, nothing is lost; the speeds are written down for the next release to be compared with |
| F2 | bench | A wrong password, a network that goes away and comes back, airplane mode on and off | the right words, and joined again by itself |
| F3 | bench | Ten minutes of bulk traffic while an app draws and a file is written | no loss of the C6 link, no fault, the free memory of the C6 comes back |

## G. LoRa and MeshCore (`dev`, test channel only)

| # | Who | What | Passes when |
|---|---|---|---|
| G1 | peer | A message each way on the test channel, a direct message each way with its receipt | both arrive once, with the right names and times |
| G2 | bench | Radio off in Settings, airplane mode, a restart in the middle of a message | nothing is sent while it is off |

## H. Update and way back

| # | Who | Image | What | Passes when |
|---|---|---|---|---|
| H1 | bench | `dev` | Update from the card in Updater, twice, so that both slots had a turn | trial, then confirmed; the C6 follows its slot |
| H2 | bench | `dev` | Refused: damaged file, wrong signature, older version, files missing | each with words of its own, and the running version stays |
| H3 | bench | `dev` | Power cut while it is written, at the first start, and in each phase of the C6's install | the badge comes up by itself, on the new or on the old version, with the C6 that belongs to it |
| H4 | bench | `dev` | An update that does not start, or whose service fails | back on the old version after three starts, and Updater says so |
| H5 | person | `rel` | An update signed with the release key, by the guide for owners | as H1; settings, networks and apps are kept |

## I. Isolation (`dev`)

| # | Who | What | Passes when |
|---|---|---|---|
| I1 | bench | The hostile apps (#623) and an app without rights at each service | every attempt is refused, only the app itself ends |
| I2 | bench | An app that takes all it can get: memory, sockets, handles, files, airtime | the others keep working, and all of it is free again after its end |

## J. Endurance (#663)

| # | Image | What | Passes when |
|---|---|---|---|
| J1 | `rel` | 100 starts by a hard reset | 100 of 100, no crash line |
| J2 | `dev` | 1,000 times an app started and stopped | the free memory is the same at the end |
| J3 | `rel` | 24 hours | one start, no crash line, no growth after the first hour (`perf/soak.toml`) |
| J4 | `rel` | `lichen-bench perf` | every target in `perf/targets.toml` met, or named in the notes |

**Order:** A, B1 to B4, C to I on the bench, J overnight, and the person's rows in one sitting of about an hour: C3, D4, D6,
E5, E6, H5.

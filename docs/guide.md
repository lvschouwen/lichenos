# Your badge with Lichen OS

A guide for the owner of a WHY2025 badge. Words in **bold** are words on the badge's screen. You need the badge, a
computer, a USB-C cable that carries data, and an SD card of 4 GB or more. Without a card the badge starts and joins
Wi-Fi, but it has no card apps and takes no updates.

## 1. Install

**Installing erases everything in the badge's own memory**, the old firmware and its settings too. The SD card is not touched.

1. Put `esptool` version 5 on the computer (`pip install esptool`) and unpack the release.
2. Connect the **left** USB-C port of the badge. The computer now has a new serial port. Use its name in place of `PORT` below.
3. Make a backup first. It is your only way back to the old firmware, and takes about 7 minutes:
   `esptool --port PORT --baud 460800 read-flash 0 0x1000000 backup.bin`
   Keep this file to yourself: it can hold your Wi-Fi password.
4. Open a terminal in the folder `install` of the release and start the installation:
   `esptool --port PORT @flash_args`
5. Wait until it says that it is done. The badge starts by itself. If it does not, unplug the cable and press the power button.

The first start takes longer: the badge also gives the radio chip its new software. **The screen can stay dark while it
does.** Leave the badge on for five minutes before you decide that something is wrong.

Back to the old firmware: `esptool --port PORT --baud 460800 write-flash 0 backup.bin`

## 2. The first start

You see **Home**. The arrows move, Enter opens, and Esc goes back (the screen calls that key **Back**).

- **Radio rules.** The radio is set for the Netherlands. You cannot choose another country yet. Elsewhere, look up the
  local rules first, and use airplane mode if you are not sure.
- **Wi-Fi.** Open **Wi-Fi**, choose **Scan for networks**, choose your network, type the password and press Enter. The
  badge joins it again at every start. Networks that ask for a user name as well do not work yet.
- **Time.** Open **Settings**, then **Date and time**. Choose your **Time zone** with Left and Right, then press Enter on
  **Set the clock**. With Wi-Fi the badge gets the time from the network; without it, set the date and time here too.
- **The SD card.** Open **Settings**, then **Storage**. A new card must be prepared once, also when Home says **SD card ready**:
  choose **Prepare this card** or **Erase everything**, and type **ERASE** if it asks. **Everything on the card is
  lost**, so copy your files to a computer first. It takes about 40 seconds. Leave the card in until you see **Card ready**.

## 3. Keys and buttons

| Key | What it does |
|---|---|
| Arrows, Enter, Esc | move, open, back |
| Esc, held for two seconds | back to Home from any app. Esc once more stops the app |
| Backspace | removes a notice, deletes a file (the screen says **Delete**) |
| Esc and Backspace together | unlock a badge that says **Locked**: hold them for a moment |
| Power button | turns the badge on |

To turn the badge off, open **Status**, then **Power**, choose **Power off** and press Enter twice. It can stay lit for
half a minute. On USB power it stays on. **Pocket lock** in Settings locks the keys once the screen has gone dark.

### Letters with accents, and other signs

Hold the <kbd>Alt</kbd> key to the right of the space bar. With it, and Shift for a capital, one key types one letter:
<kbd>e</kbd> é, <kbd>r</kbd> ë, <kbd>a</kbd> á, <kbd>q</kbd> ä, <kbd>w</kbd> å, <kbd>i</kbd> í, <kbd>j</kbd> ï,
<kbd>o</kbd> ó, <kbd>p</kbd> ö, <kbd>u</kbd> ú, <kbd>y</kbd> ü, <kbd>n</kbd> ñ, <kbd>,</kbd> ç, <kbd>s</kbd> ß,
<kbd>l</kbd> ø, <kbd>z</kbd> æ, <kbd>x</kbd> œ, <kbd>d</kbd> ð, <kbd>t</kbd> þ, and signs too: <kbd>5</kbd> €,
<kbd>/</kbd> ¿, <kbd>1</kbd> ¹, <kbd>;</kbd> ¶.

Every other letter takes two steps: first an accent with that same Alt key, which shows nothing yet, then the letter.

| Alt and | Accent | For example |
|---|---|---|
| <kbd>'</kbd> | acute | ć ń ś ý ź |
| <kbd>&#96;</kbd> | grave | à è ì ò ù |
| <kbd>6</kbd> | circumflex | â ê î ô û |
| <kbd>.</kbd> | dot above | ė ż, and on an i the ı without a dot |
| <kbd>Shift</kbd> <kbd>'</kbd> | two dots | ä ë ï ö ü ÿ |
| <kbd>Shift</kbd> <kbd>&#96;</kbd> | tilde | ã õ |
| <kbd>Shift</kbd> <kbd>.</kbd> | caron | č ě ř š ž |
| <kbd>Shift</kbd> <kbd>2</kbd> | double acute | ő ű |
| <kbd>Shift</kbd> <kbd>3</kbd> | line above | ā ē ī ū |
| <kbd>Shift</kbd> <kbd>5</kbd> | cedilla | ş ķ ļ |
| <kbd>Shift</kbd> <kbd>6</kbd> | comma below | ș ț |
| <kbd>Shift</kbd> <kbd>8</kbd> | ogonek | ą ę į ų |
| <kbd>Shift</kbd> <kbd>9</kbd> | breve | ă ğ ŭ |
| <kbd>Shift</kbd> <kbd>0</kbd> | ring | ů |
| <kbd>Shift</kbd> <kbd>/</kbd> | stroke | đ ł |

## 4. The apps that come with it

| App | For |
|---|---|
| **Apps** | install and remove card apps, and see which makers you trust |
| **Status** | the state of the badge: radio chip, Wi-Fi, SD card, version, power |
| **Settings** | screen, sound, radios, time, storage |
| **Updater** | install a new version of Lichen OS |
| **Wi-Fi** | networks |
| **Files** | look at the files on the card and check the card for damage |
| **Logs** | what the system wrote down; useful when you report a problem |
| **Notices** | messages from your apps |

## 5. Card apps, and trusting their maker

1. Prepare the card first (section 2). Then put it in the computer.
2. Copy the app's file, for example `calc.pkg`, into a folder `packages` on the card. Do not rename the file.
3. Put the card back. Open **Apps**, then **Install from the card**, choose the app and press Enter.

Each app is signed by its maker. The first time, the badge asks **Trust this publisher?** and shows what the app may use, such
as the network or the LoRa radio. Enter says yes, any other key says no. Say yes only if you got the app from someone you
trust. When a new version wants more than you allowed, the badge asks again.

To stop trusting a maker, open **Apps**, then **Publishers**. Apps that you already have keep running until you remove them.

## 6. Notices

An app can leave a message, also while you use another app. It shows for a moment at the top of the screen and then waits in
**Notices**. There Enter opens the app, Backspace removes the message. Messages are gone after a restart. **Alerts**,
**Text in alerts**, **Notice sounds** and **Status LED** in Settings decide what you see and hear.

## 7. Updates

1. Copy the three files from the folder `update` of the release into a folder `update` on the card: `manifest.sig`, `p4.bin`
   and `c6.bundle`. All three must come from the same release.
2. Put the card in, open **Updater** and choose **Install update from the SD card**. Leave the card in and the badge on.
3. When it says **Ready: restart to try it**, choose **Restart now**.

The new version is on trial at first. After the restart, open Updater again: **This start** should say **Confirmed** within a
minute or so. Your settings and apps stay.

**When it fails:**
- The Updater refuses the files: it says why and what to do. The version that runs is not changed.
- The new version does not start: the badge goes back to the old one after a few tries. Give it some minutes.
- Status says **recovery only, no Wi-Fi or LoRa** or **stopped, no Wi-Fi or LoRa**: the radio chip lost its software. Do what the
  line at the bottom of Status says: restart, or install an update from the card as described above (the version that runs, or a
  newer one), or install again with the cable.
- **No key for this update, or its key is no longer good.** Try a newer release. If that is refused too, install again with the cable.
- Nothing starts any more: install again with the cable (section 1). That erases the settings, not the card.

## 8. Airplane mode

**Airplane mode** in Settings turns Wi-Fi and LoRa off, and it stays on after a restart. If the badge is in airplane mode and
you did not choose that, its settings were damaged, for example by a power cut. Turn it off again.

## 9. What the badge does not do yet

- Bluetooth.
- Another radio country than the Netherlands.
- Updates over Wi-Fi: they come from the card.
- Show how full the battery is. The four red lights by the bottom USB-C port do: four steady lights mean full.

The full list is on the [checklist for the first release](https://github.com/lvschouwen/lichenos/issues/724).

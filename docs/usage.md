# Using Foundling

## Before you start

Stop using the card or drive. Decline requests to repair, initialise or
format it. New files can overwrite deleted pictures. If a drive is making
clicking or grinding noises, turn it off and contact a recovery lab.

Keep the original and the destination on separate physical drives.
The [feature list](features.md) describes supported formats and limits.

## In the desktop app

1. Tell Foundling what happened. Choose **I’m not sure** if the card simply
   stopped working.
2. Check the name and size of the drive. You can also open a disk image.
3. Read the proposed search plan. The window runs as you. Protecting a
   physical drive can require the system’s administrator prompt.
4. Review the previews. A name, thumbnail or unverified result does not
   establish that the whole file survived.
5. Save the selected files to another drive. Open the copies and verify
   their contents before reusing the source.

[Choose a drive](screenshots/02-drive-light.png) ·
[Review a search plan](screenshots/03-plan-light.png) ·
[Inspect the results](screenshots/06-results-light.png) ·
[Save copies](screenshots/07-save-light.png)

## Share saved copies

After saving files, choose **Share with Zynk…**. Pick **Send to a device or
contact…** or **Share a download link…**. In the file picker, select the
copies you want from the recovery folder. A folder can contain earlier saves
from the same day, so check the names and contents carefully. Cancelling the
picker leaves the files where they are.

The [Zynk desktop app](https://zynk.it/) opens its recipient picker or link
form. Review the selection there before sharing. Foundling never sends a
file or creates a link itself. The action is unavailable for disk images,
cancelled saves and saves with no files. Demo mode never opens real files.

If Foundling cannot find Zynk, open the saved folder and choose files
in Zynk directly. The **Amazynk** button at the bottom of the sidebar
lists the other apps. **Discord** opens the community invite in your
browser. It does not attach a report, a log or any files.

[Sharing choices](screenshots/08-zynk-light.png) ·
[More from Amazynk](screenshots/09-amazynk-light.png)

## Try a disposable example

Follow the [build instructions](../HACKING.md#build) first. From the project
directory you can run the demo without reading a drive, or generate a
quick-formatted card containing deleted photos and one partly overwritten
file. Use a fresh path for the example image.

```sh
cargo run --locked -p foundling-gui -- --demo
cargo run --locked -p foundling-testkit --example make-card -- target/card.img
cargo run --locked -p foundling-cli -- scan target/card.img
cargo run --locked -p foundling-cli -- recover target/card.img --to target/demo-copies --only jpg
```

## Command line

An installed `foundling` shows help in a terminal. Use `foundling --gui`
to open the window or `foundling --cli` in scripts. The
[manual](../packaging/linux/foundling.1) lists the commands and flags.

In these Linux examples, replace `/dev/sdb` with the **source** after
checking the model and size. Verify that `/media/other-drive` is mounted on
a different physical disk with enough space. Never run a command against a
device identified by guesswork.

```sh
cargo build -p foundling-cli
./target/debug/foundling devices
sudo ./target/debug/foundling scan /dev/sdb
sudo ./target/debug/foundling recover /dev/sdb --to /media/other-drive/Recovered

# SSDs and failing drives: copy once, then work on the copy.
sudo ./target/debug/foundling image /dev/sdb /media/other-drive/sdb.img
./target/debug/foundling scan /media/other-drive/sdb.img --mapfile /media/other-drive/sdb.img.map

# BitLocker, LUKS or APFS software FileVault: --key asks without echoing it.
sudo ./target/debug/foundling recover /dev/sdb --key --to /media/other-drive/Recovered
# VeraCrypt / TrueCrypt AES-256-XTS (optional --pim N):
sudo ./target/debug/foundling recover /dev/sdb --veracrypt --to /media/other-drive/Recovered

# A NAS: scan one disk and the others connected are found; or name a folder of images.
./target/debug/foundling recover ~/nas-disks/ --to /media/other-drive/Recovered

# A video that won't play, rebuilt with a good one from the same camera.
./target/debug/foundling repair-video --reference GOPR0041.MP4 GOPR0042.MP4 GOPR0042-repaired.MP4
```

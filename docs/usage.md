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

## Deleted files on this computer

This workflow is available in the desktop app starting with version 0.2.0.

1. Check the Trash or Recycle Bin first. If the file is there, use the
   system’s restore command. You can open it from Foundling’s **Location**
   screen. Check backups and cloud version history too.
2. For a permanently deleted photo, PDF or video, tell Foundling you deleted
   files. Choose **Downloads**, **Desktop**, **Documents**, **Pictures** or
   **Choose a folder…**. If the folder itself is gone, choose its parent
   or **This computer**. Choose **Continue**. On a single-drive laptop,
   **More options** opens the disk image and NAS choices.
3. Read the warning. The safest option is to shut down and scan from another
   system. If you continue on this computer, close other apps and avoid downloads.
   Confirm the risk, choose **Search now** and allow access to the drive.
4. **Quick search** checks file records on the drive. If Foundling can’t read
   any records, it tells you. **Show all files** lets you check other folders.
   Choose **Back to selected folder** to narrow the list again.
5. **Try a deeper search** looks for file contents across all file types.
   Your preferred type opens first. Check **Found by content** for files
   whose original folder is unknown. They may have come from elsewhere.
   A deeper search takes longer and replaces the current results, so save
   any files you need first. Check the previews and choose what to keep.
6. Connect another physical drive when you’re ready to save. A folder or
   partition on the same drive won’t work.

The running system can overwrite deleted data. SSDs may already have erased
it, and encryption can prevent access, particularly on newer Macs. A folder
must exist on an identifiable local drive. A cloud-only file needs the
cloud provider’s recovery tools.

[Choose Downloads](screenshots/20-downloads-light.png) ·
[Review the quick search](screenshots/21-quick-search-light.png) ·
[See folder results](screenshots/23-downloads-results-light.png) ·
[When the folder has no matches](screenshots/24-downloads-empty-light.png) ·
[After a deeper search](screenshots/25-downloads-deep-light.png)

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
lists the other apps, including Dozed on Linux. **Discord** opens the
community invite in your browser. The link names Foundling as the source.
It does not attach a report, a log or any files.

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

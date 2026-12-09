# VidLibOrganizer

Tidies up big video collections on Windows. Everything happens on your computer, nothing is uploaded.

- **Sort & rename** names every video after its folder, with a number, longest first. It can also move short videos aside and find copies of the same video, even if they were re-encoded.
- **Duplicate finder** finds identical files across all your folders and drives.
- **`sort-videos`** does the sorting in a terminal.

Deleted files go to the Recycle Bin, and sorting can be undone.

![The Sort & rename page, with two sets of duplicates](screenshot.png)

## Install

1. Download the setup file from the [latest release](https://github.com/0langa/VidLibOrganizer/releases/latest) and run it. It isn't signed, so Windows may say "Windows protected your PC". Click "More info", then "Run anyway".
2. Sort & rename needs ffmpeg. Install it with this command, then start the app again:

```powershell
winget install Gyan.FFmpeg
```

## Sort & rename

Choose a folder, click **Check folder** and look at what would change. Nothing happens before you click **Go**.

```text
Holiday                             Holiday
  IMG_2041.mp4      (2:10)            Holiday1.mp4      (12:31)
  IMG_2041 (1).mp4  (2:10)            Holiday2.mp4      (2:10)
  beach.mp4         (12:31)    ->     short-videos-Holiday
  clip.mp4          (0:08)              short-videos-Holiday1.mp4
  notes.txt                         other-files
                                      notes.txt
```

- Every folder is numbered on its own, and so are its subfolders.
- You choose how many seconds count as short. With 0, nothing is moved aside.
- Everything that isn't a video goes into one `other-files` folder in the folder you chose. Hidden files stay where they are.
- Duplicates are videos of about the same length in the same folder that look the same. The best copy stays: the one with sound, then the highest resolution, then the biggest file. You see pictures of all copies and can change the choice.

## Terminal

After installing, open a new terminal, go to a folder and type `sort-videos`. It shows a small menu and stays open until you type `q`. `sort-videos --help` lists options that run without asking.

Here, duplicates can also go into a `duplicate-videos` folder, where you delete the ones you don't want. The last one of each set goes back by itself.

## Duplicate finder

Add your folders or drives and pick a way to compare:

- **Quick** looks at the size and at samples from all over each file. A copy with a small damaged part can slip through.
- **Every byte** compares the files completely. That can take hours.

**Select all extra copies** keeps the copy in the folder that is highest up in your list. One copy of each always stays.

## Good to know

- DVD and Blu-ray folders (`VIDEO_TS`, `BDMV`) are left alone. A camcorder card (`AVCHD`) isn't sorted either, but the duplicate finder does look for copies of its clips. Videos that aren't in any folder, but directly on a drive, aren't sorted.
- Videos that are only in the cloud, like in OneDrive, have to be downloaded before you can sort them. The app doesn't do that by itself.
- If a video in a folder is open in another program, that folder is left as it was. Close the program and try again.
- The app remembers what it did in a hidden file called `.sort-videos-undo.jsonl` in the folder you sorted. Without it, there is no undo.
- The app only deletes what can go to the Recycle Bin. USB sticks and network drives have none, so nothing is deleted there, and a video that is bigger than the Recycle Bin stays, too. When the Recycle Bin is full, Windows throws out its oldest files, and those can't be brought back.
- If the app is cut off in the middle of a folder, by a power cut for example, the next check puts that folder back the way it was.

## Build it yourself

You need [Rust](https://rustup.rs) with the Visual Studio C++ Build Tools. `Launch.cmd` builds and starts the app.

```powershell
cargo test --workspace
npx @tauri-apps/cli@2 build
```

The second command makes the setup file in `target\release\bundle\nsis`.

- `crates/vidlib-sort`: reading videos, finding copies, sorting and undoing.
- `crates/vidlib-engine`, `crates/vidlib-fileops`: the duplicate finder.
- `src-tauri`: the app, and `sort-videos` in `src/bin`.
- `ui`: the window, in plain HTML, CSS and JavaScript.

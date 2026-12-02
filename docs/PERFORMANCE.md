# Making Windows VMs fast on a Mac

This page explains, in plain words, every choice Lodge makes to make Windows
on Apple Silicon start sooner and feel quicker, what each one costs, and how
sure we are that it helps. "Built" means it's in Lodge now. "Measured" says
where a number came from. Anything only a real Mac can prove says so.

A quick picture of where time goes in a VM helps. Three things decide how a
VM feels:

1. **The CPU.** Apple's hypervisor runs Windows' instructions directly on the
   Mac's own cores, so raw CPU speed is already close to the Mac's. What we
   can still get wrong is how many virtual CPUs (vCPUs) we give it and how we
   describe them to Windows.
2. **The devices.** Every time Windows reads the disk, sends a network packet
   or draws the screen, it talks to a pretend device that QEMU acts out in
   software. Some pretend devices are "emulated": they copy a real piece of
   hardware register by register, and each register touch makes the CPU stop
   Windows, switch to QEMU, and switch back. Others are "paravirtual"
   (virtio): designed for VMs, they let Windows hand over a whole batch of
   work in one go. Paravirtual devices are the biggest win available.
3. **Waiting for Windows itself.** Booting, installing and signing in take
   tens of seconds even on fast hardware. The best trick here is to not boot
   at all: save the running VM and bring it back.

## The disk: virtio with its own thread (built)

**What it is.** VMs that Lodge installs by itself (`lodge create
--unattended`) get a **virtio-blk** disk instead of the NVMe disk used before.

**Why it's faster.** An NVMe disk is emulated hardware. It's decent, but each
read or write goes through more back-and-forth between Windows and QEMU. With
virtio-blk, Windows puts requests in a shared queue and taps QEMU once for
the whole batch.

Lodge adds three more things to it:

- **Its own I/O thread.** Normally QEMU handles disk requests on its main
  thread, the same one that handles the screen, the keyboard and timers. A
  dedicated thread (`-object iothread`) means a big copy in Windows doesn't
  make the mouse stutter, and the other way round.
- **One queue per vCPU** (`num-queues`). Each virtual CPU in Windows gets its
  own lane to the disk, so two programs reading at once don't queue behind
  each other.
- **`discard=unmap` and `detect-zeroes=unmap`.** When Windows deletes a file
  or writes a block of zeros, the space goes back to the Mac. The disk file
  stays as small as what Windows actually uses, and zero-filled blocks cost
  no writing at all.

**The cost.** Windows has no virtio driver built in, so it can't install onto
this disk without help. Lodge's setup CD carries the driver (viostor) in a
folder named `$WinPEDriver$`, which Windows Setup loads by itself. Older VMs
keep NVMe, which needs no driver.

**Other disk settings, and why:**

- **The Mac's file cache stays on** (`cache.direct=off`). Windows also caches,
  so some data is held twice in memory. Turning the Mac's cache off would
  save that memory, but on macOS it also makes QEMU wait for the SSD on every
  read, which is slower. We picked speed.
- **Threads for disk work** (`aio=threads`). Linux has faster kernel features
  for this, but macOS doesn't offer them to QEMU, so a small pool of helper
  threads is the best choice there.
- **Skipping "flush to disk" while installing** (`cache.no-flush=on`, only
  until the install finishes). Windows Setup asks for every write to be
  forced onto the SSD, thousands of times. Ignoring those requests makes the
  install noticeably quicker. The risk: if the Mac loses power mid-install,
  the half-installed Windows is damaged. You'd be reinstalling anyway, so
  it's a good trade. Lodge switches flushes back on automatically once
  Windows reports it's installed.

**Measured:** QEMU accepts the setup and Windows' firmware boots with it (CI
and this repo's tests). How much faster it is for Windows can only be
measured on your Mac; `scripts/win11-e2e.sh` runs Windows' own disk
benchmark (winsat) and reports the numbers.

## The CPU: the right number of cores, described honestly (built)

**How many.** An M1 has 4 fast "performance" cores and 4 slow "efficiency"
cores. macOS decides which core runs what, and Lodge can't pin a vCPU to a
fast core. If a VM has more vCPUs than the Mac has fast cores, some of
Windows' work lands on slow cores, and Windows doesn't know they're slow, so
it can wait on the slowest one. So for Windows, Lodge now suggests **the
number of performance cores minus two** (kept between 2 and 8), leaving two
fast cores for macOS and QEMU's own threads (the disk thread, the screen).
Lodge reads the count from macOS (`hw.perflevel0.physicalcpu`). On an M1
that's 2 vCPUs; on an M1 Pro (8 performance cores), 6. `--cpus` still
overrides it.

**How they're described.** Lodge tells Windows the vCPUs are cores of one
processor (`sockets=1,cores=N,threads=1`). Without that, QEMU may describe
them as separate processors, and Windows Home and Pro limit how many
processor sockets they use, and schedule worse across sockets.

**Measured:** the command line is unit-tested. Whether 2 or 4 vCPUs is faster
on your M1 for what you do is worth trying both ways; winsat's CPU score in
`lodge report` makes that comparison easy.

## The screen: a bigger, resizable display and Remote Desktop (built)

There are two ways to see Windows, and they suit different things.

**The VM window (QEMU).** During install Lodge uses `ramfb`, a plain screen
that works before any driver loads, but is stuck at one size. Once Windows
reports that the **virtio-gpu** driver (viogpudo) loaded, Lodge switches the
VM to the virtio display, which can be any size you set with
`--resolution`, and the window scales to fit (`zoom-to-fit`). Neither has 3D
acceleration; Windows draws everything with the CPU.

**Remote Desktop (`lodge rdp <name>`).** This is the "think outside the box"
one, and probably the biggest improvement in how Windows *feels*. Instead of
showing the VM's screen, you connect to Windows over Remote Desktop, the
same way people reach office PCs. Windows itself then encodes the screen
as video (H.264) and the Mac's free **Windows App** decodes it with the Mac's
video hardware. That gives you:

- a sharp picture at the Mac's full Retina resolution, resized live as you
  resize the window;
- smoother scrolling and video than the plain VM screen;
- copy and paste between Mac and Windows;
- full screen on its own Space, like any Mac app.

Lodge turns Remote Desktop on during the unattended install, opens its
firewall rule, and gives each VM its own port on 127.0.0.1 only (nothing on
your network can reach it). `lodge rdp` writes a `.rdp` file and opens it.

**The cost.** Remote Desktop needs Windows to be booted and signed-in-able
(it is), and Windows Home doesn't include the Remote Desktop server; Lodge
installs the Pro edition for this reason.

**Measured:** the port forward is checked in CI. How it feels is yours to
judge; the e2e script checks Windows answers on it and times how quickly.

## Not booting at all: suspend and resume (built)

**What it does.** `lodge suspend <name>` freezes the VM, writes its memory
and every device's state to a file in the VM's folder, and closes it.
`lodge start <name>` then brings it back exactly as it was, with your
programs still open, in roughly the time it takes to read that file from the
SSD, instead of the 30 to 60 seconds Windows takes to boot and sign in.

**How it works.** QEMU has a feature for moving a running VM to another
computer ("migration"). Lodge points it at a file instead of a network
connection. It pauses the VM first, so the copy is consistent. On QEMU 9 or
later (what Homebrew installs today), Lodge also turns on two extras:
`mapped-ram`, which writes each page of memory to a fixed place in the file
so the save can be split up, and `multifd`, which then writes it with several
threads at once (one per vCPU, up to 8), using more of the SSD's speed.

**The cost.** The file is as big as the memory Windows is actually using (an
idle Windows uses 2 to 4 GB). NVMe disks can't be saved by QEMU, so only VMs
with the virtio disk can suspend; Lodge says so if you try on an older one.
A suspended VM's settings can't be changed until it's started again (`lodge
stop --force` throws the saved state away instead).

**Measured, here:** with QEMU's software CPU, a 1 GB VM sitting in its
firmware saved in **0.3 seconds (34 MB)** and resumed to running in **0.26
seconds**. That only proves the mechanism; it's not a Windows number. On an
M1, whose SSD reads and writes around 2 to 3 GB a second, a Windows VM using
3 GB should save and resume in very roughly 1 to 3 seconds. The e2e script
measures the real figure and compares it with a cold boot.

## Windows itself, tuned for living in a VM (built, can be turned off)

During its first sign-in, Lodge's script changes four Windows settings
(skip them with `--no-guest-tweaks`):

- **Hibernation off.** Windows keeps a hibernation file as big as a large
  share of its memory and writes to it at shutdown. In a VM, Lodge's
  suspend does that job better, so the file just wastes disk and time.
- **The High Performance power plan.** On the balanced plan Windows "parks"
  idle CPUs and slows them down, then takes time to wake them; in a VM that
  shows up as lag.
- **The screen never turns off.** A blank VM screen saves no power, and
  waking it is a pause.
- **Transparency effects off.** Without 3D acceleration, see-through
  windows and the Start menu's blur are drawn by the CPU.

It also runs Windows' own benchmark tool, `winsat`, when you pass
`--benchmark`, and sends the results back to Lodge (see "How Lodge hears
from Windows" below).

## Installing with no typing (built)

Not a speed-up of the VM, but of you: before, installing Windows meant
catching a "press any key" prompt, a registry edit, a network-skip command
and a driver install by hand. Now `lodge create --unattended` builds a small
**setup CD** (a disc image; a CD so Windows can never mistake it for the disk to install onto) with:

- `autounattend.xml`, Windows' own answer file. Windows Setup looks for it on
  every drive and answers its own questions from it: language, disk layout,
  edition, your account, skipping the network and Secure Boot checks.
- the virtio drivers (disk and network loaded during Setup; display and the
  rest installed at the first sign-in);
- a short PowerShell script for the first sign-in (the tweaks above, Remote
  Desktop, and reporting back).

Lodge also presses Enter at the "press any key to boot from CD" prompt for
you, and stops pressing as soon as the installer starts loading (it watches
how much of the ISO has been read), so no key ever reaches Windows Setup.

Two things stay yours, on purpose. **Microsoft's license terms**: Setup
stops at that page for you to accept, unless you pass
`--accept-windows-license` to say you've read and accept them. And
**activation**: Lodge picks the Pro edition with Microsoft's public "generic"
key, which installs Pro but doesn't activate it; enter your own product key
in Settings to activate. Your account's password sits on the setup CD
until the install finishes, then Lodge deletes that disk.

## How Lodge hears from Windows

The VM has no shared folder yet, so how does Windows tell Lodge "I'm done"?
QEMU's built-in network has a feature called `guestfwd`: when Windows opens a
connection to the made-up address 10.0.2.100 port 6000, QEMU connects it to
a command on the Mac instead. Lodge's command just appends whatever arrives
to `guest-report.log` in the VM folder. The first-sign-in script sends one
line of JSON for each event ("ready", each benchmark, "done"). `lodge report`
prints them. This needs no server, no open port on the Mac and nothing for
you to install.

## Ideas not built yet, best first

- **Instant new VMs from a template.** APFS, the Mac's file system, can copy
  a file in a moment without using extra space until the copy changes
  ("clones"). Install Windows once, suspend it, and every new VM could be a
  clone of that disk and that saved state: a fresh, signed-in Windows in
  about the time a resume takes, using almost no extra disk. A small "pool"
  of these kept ready would make `lodge create` feel instant. This builds
  directly on suspend.
- **Snapshots** the same way: clone the disk (and saved state) to keep a
  point to roll back to.
- **Smaller saved state.** Before suspending, a memory-balloon driver
  (virtio-balloon, in virtio-win) can ask Windows to hand back memory it's
  only using as cache, so there's less to write and read.
- **Faster networking.** QEMU's built-in network ("user mode") is simple and
  needs no permissions but tops out well below the Mac's real network speed.
  Apple's `vmnet` is much faster but needs Lodge to run as root or carry an
  entitlement Apple only grants on request. Worth it for big downloads.
- **Shared folders** (virtiofs) so files don't need to go through the
  network at all.
- **3D graphics.** Windows on Arm has no virtio 3D driver today, so this
  waits on driver work outside Lodge; Remote Desktop is the best answer for
  now.

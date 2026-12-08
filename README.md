# leaflash

> [!IMPORTANT]
> Though the repository heavily relies on LLM for coding, we ensure that each functionality have been extensively tested on our real devices, including various edge cases and our team members are dogfooding the tool as well. 

![leaflash](./leaflash-main.png)

Command-line tool to install firmware on a [LeafKVM](https://www.crowdsupply.com/leafkvm/leafkvm) over USB.

## Download

Get the binary for your system from [Releases](https://github.com/Leafkvm/leaflash/releases/latest), for example on Linux:

```sh
curl -L -o leaflash https://github.com/Leafkvm/leaflash/releases/latest/download/leaflash-linux-amd64
chmod +x leaflash
```

## Update the firmware

1. Put the board in loader mode: in the web UI (Settings > Advanced > Loader mode), from the LCD menu, or hold the BOOT button while powering on and choose Boot > Loader mode.
2. Connect the board's USB-C port to your computer.
3. Run:

```sh
leaflash install          # latest firmware; your settings and files are kept
leaflash install --wipe   # factory reset: erases everything on the board, then installs
```

leaflash downloads the firmware for your board, shows what it is going to do and asks before writing.

If the board's debug UART is connected, add `--uart`: leaflash can then switch a running board into loader mode itself and check the new firmware afterwards.

## Other commands

- `leaflash info` shows the connected board and its state. It changes nothing.
- `leaflash reset` reboots a board in loader mode into its system; `leaflash reset loader --uart` takes a running board to loader mode.
- `leaflash flash -i image.img` writes a local image to the board's SD card.

`leaflash --help` and `leaflash <command> --help` list everything else.

## Linux

To use leaflash without root, install its udev rules once:

```sh
leaflash udev-rules | sudo tee /etc/udev/rules.d/70-leafkvm.rules && sudo udevadm control --reload-rules && sudo udevadm trigger
```

## Windows

Loader mode needs no driver. A board in mask ROM mode needs the WinUSB driver once: install it with [Zadig](https://zadig.akeo.ie/) for the device with USB ID `2207 110F`.

## Build

```sh
cargo build --release
```

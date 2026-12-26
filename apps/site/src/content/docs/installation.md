---
title: Install
slug: installation
description: Install the server and client on one Mac, or pair clients on other Macs.
section: Guides
sectionOrder: 1
order: 2
published: true
---

# Install

Download the macOS disk image from the [Releases page](/releases/). Open it, drag Polymux into Applications, then eject the disk image and open Polymux from Applications. Setup lets you start the bundled server on this Mac or pair with one that's already running. If the installer isn't available, use the source instructions below. Older Electron downloads are a different app.

## Requirements

- **Mac download:** an Apple silicon Mac running macOS 26 or later. macOS 26 has been compile-checked but not yet run on a real macOS 26 Mac; macOS 27 is the tested release.
- **Build from source:** Xcode 27 for the client; Rust (Cargo), Git, and a C compiler for the server. Xcode’s command-line tools provide the compiler on macOS.

## The Mac app

The Mac app uses Stable updates by default. To get newer development builds, choose **Dev** under **Settings › Versions › Client channel**. Switching back to **Stable** waits for a newer stable build rather than reinstalling an older version. **Server channel** controls server updates separately.

The Mac app carries its own copy of the server. On a Mac with no Polymux yet, it starts that server at login and connects to it, with nothing else to install. Turn it off under **Settings › Network › This Mac**.

If you join a network from a new install, the app retires its own server while it's still empty. If this Mac's server has chats on it, the app asks whether to keep the two networks separate or merge them.

To change which Mac is the server, join its network from a new install, open the network in **Settings › Network**, and choose **Move server**. Chats, bots, the vault and your devices go with it. Logins for tools on the old Mac, and files outside Polymux's data folder, stay behind.

To combine two networks, open the one you're giving up in **Settings › Network** and choose **Merge network**. Its chats, bots and vault come to the other network, and its server stops. Bots start a new working context and keep their chats and memory, schedules arrive paused, and plugins stay behind. The merge screen lists which devices gain or lose access first.

## Get the source

Clone the native development branch, `dev`, on each Mac you are installing on:

```sh
git clone --branch dev https://github.com/CarlvinceTan/polymux.git
cd polymux
```

Run the following commands from that folder. Client commands use a local development signature.

## One Mac

Install both parts together:

```sh
POLYMUX_SIGN_IDENTITY="-" POLYMUX_TEAM_ID="" \
  ./scripts/install.sh both
```

This installs the app in Applications, starts the server at login, and connects the app to it.

## Server

For a Mac that only needs to run your agents:

```sh
./scripts/install.sh server
```

Keep this Mac awake and connected when you want your agents available.

## Client

For another Mac that only needs the chat app:

```sh
POLYMUX_SIGN_IDENTITY="-" POLYMUX_TEAM_ID="" \
  ./scripts/install.sh app
```

Open Polymux, then pair it with your server.

## Terminal

Once a stable Mac release is available, this command installs just the CLI on an Apple silicon Mac. It does not install the app, start a server, or overwrite an existing `polymux` executable:

```sh
curl -fsSL https://polymux.com/install-cli.sh | sh
```

To download the same Mac disk image as the website, run:

```sh
~/.local/bin/polymux app download
```

The `.dmg` is saved in the current directory. Open it and drag Polymux to Applications.

### Linux

Linux runs the server from the CLI; there is no desktop app. With Rust (Cargo), Git, and a C compiler installed, clone the source as above and run:

```sh
./scripts/build.sh server
./dist/server/polymux serve
```

## Pair another Mac

1. On an already connected client, open **Settings → Network**, choose the network, and press **+** beside the close button to get a pairing link and QR code.
2. Open the link on the new device. If it opens in a browser, choose **Open Polymux**. You can also paste the link under **Settings → Network → Join network**.

On iPhone, you can scan the QR code or paste the link on the **Connect to Your Server** setup screen. The iPhone runs the client only; leave your server running on the other device.

For a server-only installation, generate a link on the server Mac instead. Replace `SERVER_ADDRESS` with the address printed by the installer:

```sh
~/.local/bin/polymux pair --url "SERVER_ADDRESS"
```

Pairing links contain credentials. Share them privately, and use the complete link rather than just the server address.

## If something is not working

- **Cannot connect:** check that the server is running and try a fresh pairing link. Other devices connect through an encrypted tunnel, or through a transport plugin such as Tailscale. If the tunnel is turned off on the server, install a transport plugin.
- **Chats open but replies fail:** check your provider and **Default model** in **Settings → Models**.

To update, pull the source version you want and rerun the relevant install command. Release builds check for updates automatically; use **Polymux → Check for Updates…** to check now. Next, [choose a model](/docs/models-and-agents/) and [start a conversation](/docs/).

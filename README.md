# JunkCam

Turns old phones into **really** good web cams.

Requires

* Linux
* An android phone
* ffmpeg
* adb
* a v4l2loopback device (optional)
* Kitty, ghostty or another terminal supporting kitty protocols

## What is this?

JunkCam comes in two pieces

* A minimal android app that runs on Lollipop (22) or later
* A host app that runs in a terminal that supports Kitty protocols (e.g Kitty or ghostty)

Multiple phones can connect over USB or wifi and the host app will make use of the features they support so they can act as general purpose webcams or as controlled devices for recording high quality video.

## Why?

Modern phones have really good cameras. Much better than the ones you get on webcams unless you spend a lot of money. And old phones are cheap or free.

Using old phones as webcams isn't a new idea, but existing options like Iriun Webcam are non-free and don't make the best use of the hardware. JunkCam allows you to record in the highest resolution each phone supports (including 4k) and lets you take control of focus, zoom, iso settings, face tracking, microphone noise cancelling and more. It's also designed to work with phones with dodgy USB ports (a common issue) and still get the best from them.

I put JunkCam together when I needed to record an author video to promote [a book](https://www.walker.co.uk/9781529531312/traitors-magic/), so its initial use case was recording high quality video clips for editing. I later added more features to support the following use cases:

* General purpose web cam for video calls
* Remote monitoring of 3D prints and laser cuts
* High quality video recording

## General Usage

Install the prerequisites

```
sudo apt install ffmpeg adb v4l2loopback-dkms pulseaudio-utils
```

If you have working rust and android development environments setup, the easiest thing to do is connect your phone then run

```
make install
```

Otherwise, install the apps manually from the binary releases.

To connect a phone either

* Enable USB debugging and plug it into the host and pair 

or

* Enter the ip address and port of the host (e.g http://192.168.0.42:5556) and connect to the same wifi network

To use wifi the host needs to be started with

```
junkcam --record --bind 0.0.0.0
```

When possible connect by USB, but wifi is required for remote use cases or phones with dodgy USB ports.

(note absolutely no security is provided in wifi mode, use it only on a network you 100% trust)

Multiple phones can be connected at once. They appear as per below.

![Junk Cam with two phones connected](screenshot.png)

It works in two modes

## Record Mode

Launch with 

```
junkcam --record
```

JunkCam will operate as a simple recording studio that allows one or more video feeds to be recorded to disk.

Press space to start recording. Press space again to stop.

Files are written to the directory where JunkCam was started.

A separate audio feed can also be captured from an attached microphone. This can be used as the video audio stream (but beware lip sync latency issues) or written to disk separately.

Two options are available in record mode

* Blank screen while recording (to prevent your eyes wondering away from the lens)
* Store and send / streaming

Streaming mode sends video to the host in real time. Store and send records to the phone's local storage, then sends the video when recording stops.

Store and send avoids latency/connection issues and is reccomended for achieving best quality when recording short clips.

## WebCam Mode

By default, if launched with no flags, JunkCam makes attached phones available as loopback devices that can be used in any program that requires a video stream.

You'll need to setup the loopback devices first. The devices occasionally get into a bad state, the following incantation removes the module and sets up 3 new devices ready for use.

```
sudo modprobe -r v4l2loopback && sudo modprobe v4l2loopback devices=3 video_nr=10,11,12 card_label="Junk Cam" exclusive_caps=1
```

Then you're ready to go.

If your phone supports it, have a play with the zoom and face tracking settings. It's likely you can get much better video call experience if you're switching from a standard web cam.

## Recording Tips

The video feed in the terminal is a low(ish) res preview, don't be put off if it doesn't look like stunning 8k.

For a talking head video Full HD at 30fps is probably what you want to use.

Upping the Mbps above 60 probably doesn't have a noticeable effect on quality unless you are recording in 4k or at 60 fps, but it does consume more disk space. Since my videos are short I've been recording at 120 just because I can.

Auto focus is great for setting things up, but I usually disable it once the shot is framed so the camera can't choose to refocus midway through.

## Android App Details

Requires JDK 17+ and the Android SDK (`android/local.properties` points `sdk.dir` at it).

```
cd android && gradle assembleDebug
adb install -r app/build/outputs/apk/debug/app-debug.apk
```

It has been tested mainly on a moto g22, but also on a 4k moto g7 plus and a variety of early devices.

## Protocol

The wire format — handshake, packet header, the state the phone reports, and the commands the receiver sends back — is in [PROTOCOL.md](PROTOCOL.md).


## Licence

JunkCam is released under the [GNU General Public License v3.0 or later](LICENSE).

## Found this useful?

JunkCam is free software, but I enjoy eating and having shelter. If you found it useful, why not [buy my book](https://henrycoles.com/traitors-magic/)? Or sponsor me on github?

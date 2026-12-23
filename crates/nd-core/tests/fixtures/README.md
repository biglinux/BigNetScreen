# Encoded test fixtures

`nvenc-idr-160x96.h264` is one Annex B access unit (AUD, SPS, PPS, IDR) from
`nvh264enc` at 160x96, constrained baseline, as BigNetScreen configures it.
Its SPS has a VUI without `bitstream_restriction` and three reference frames,
the case `pipeline::decode_buffer` rewrites. Regenerate it on an NVIDIA machine
with:

```sh
gst-launch-1.0 videotestsrc num-buffers=2 \
  ! video/x-raw,width=160,height=96,framerate=60/1 \
  ! nvh264enc preset=low-latency-hq rc-mode=cbr bitrate=500 gop-size=60 \
      bframes=0 zerolatency=true aud=true \
  ! video/x-h264,profile=constrained-baseline,stream-format=byte-stream,alignment=au \
  ! filesink location=out.h264
```

and keep the bytes before the second access unit delimiter.

`mpegtsmux-pat.ts` is one 188-byte PAT packet from `mpegtsmux` (GStreamer
1.28.9): an adaptation field of stuffing (length 166) in front of program 1,
whose PMT is on PID 0x20. Regenerate it with:

```sh
gst-launch-1.0 videotestsrc num-buffers=10 ! x264enc ! h264parse \
  ! mpegtsmux ! filesink location=out.ts
```

and keep the first packet on PID 0.

`subtitles-indexed.mkv` and `subtitles.mp4` are six black seconds with two
subtitle tracks: the first holds "Other track" from 0.5 s to 1.5 s, the
second "First <i>line</i>" from 1 s to 2.5 s and "Second & last" from 4 s to
5 s. FFmpeg indexes every subtitle block of the Matroska file in its Cues;
the MP4 carries the lines as `tx3g` samples. With `main.srt` and `other.srt`
holding those lines, regenerate them with:

```sh
ffmpeg -f lavfi -i color=black:size=16x16:rate=1:duration=6 -i other.srt \
  -i main.srt -map 0 -map 1 -map 2 -c:v libx264 -c:s srt -bitexact \
  -fflags +bitexact subtitles-indexed.mkv
ffmpeg -f lavfi -i color=black:size=16x16:rate=1:duration=6 -i other.srt \
  -i main.srt -map 0 -map 1 -map 2 -c:v libx264 -c:s mov_text -bitexact \
  -fflags +bitexact subtitles.mp4
```

`uneven-clusters.mkv` is 15 seconds of H.264 at 5 frames per second in three
clusters, one a key frame. The first cluster is under 16 KiB and the others over,
so FFmpeg writes their sizes in fields of two and three bytes. Regenerate it with:

```sh
ffmpeg -f lavfi -i color=black:s=64x64:r=5:d=5,noise=alls=20:allf=t \
  -f lavfi -i testsrc2=s=64x64:r=5:d=10,noise=alls=40:allf=t \
  -filter_complex "[0][1]concat=n=2:v=1,format=yuv420p" -c:v libx264 -crf 33 \
  -g 25 -keyint_min 25 -sc_threshold 0 -bf 2 -bitexact -fflags +bitexact \
  uneven-clusters.mkv
```

`ticks-44100.dts` is a second and a half of DTS at 44.1 kHz with a tick at its
start and one second later, in packets of 512 samples. Regenerate it with:

```sh
gst-launch-1.0 audiotestsrc wave=ticks num-buffers=130 samplesperbuffer=512 \
  ! audio/x-raw,format=S16LE,rate=44100,channels=1 ! wavenc \
  ! filesink location=ticks.wav
ffmpeg -i ticks.wav -strict -2 -c:a dca -b:a 192k -bitexact ticks-44100.dts
```

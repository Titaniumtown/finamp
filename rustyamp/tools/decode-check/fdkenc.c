// Makes HE-AAC files for the decode check: ffmpeg's own AAC encoder does
// not make them. Encodes 16-bit PCM from stdin with the system's
// libfdk-aac and writes the stream to stdout.
//
//   fdkenc <object type: 2 plain, 5 HE-AAC, 29 HE-AAC v2> <bit rate> <rate> <channels>
//          <transport: 2 ADTS> <signalling: 0 implicit> > out.aac
//
// Built by check.py (gcc fdkenc.c -lfdk-aac) when the library is there.
#include <fdk-aac/aacenc_lib.h>
#include <stdio.h>
#include <stdlib.h>
int main(int argc, char **argv) {
  int aot = atoi(argv[1]), bitrate = atoi(argv[2]), rate = atoi(argv[3]), ch = atoi(argv[4]), tt = atoi(argv[5]), sig = atoi(argv[6]);
  HANDLE_AACENCODER e; if (aacEncOpen(&e, 0, ch) != AACENC_OK) return 1;
  CHANNEL_MODE mode = ch == 1 ? MODE_1 : ch == 2 ? MODE_2 : ch == 6 ? MODE_1_2_2_1 : ch == 8 ? MODE_7_1_BACK : MODE_1_2_2;
  if (aacEncoder_SetParam(e, AACENC_AOT, aot) || aacEncoder_SetParam(e, AACENC_SAMPLERATE, rate) ||
      aacEncoder_SetParam(e, AACENC_CHANNELMODE, mode) || aacEncoder_SetParam(e, AACENC_CHANNELORDER, 1) ||
      aacEncoder_SetParam(e, AACENC_BITRATE, bitrate) || aacEncoder_SetParam(e, AACENC_TRANSMUX, tt) ||
      aacEncoder_SetParam(e, AACENC_SIGNALING_MODE, sig) || aacEncoder_SetParam(e, AACENC_AFTERBURNER, 1)) return 2;
  if (aacEncEncode(e, NULL, NULL, NULL, NULL) != AACENC_OK) return 3;
  AACENC_InfoStruct info; aacEncInfo(e, &info);
  fprintf(stderr, "frame %d, encoder delay %d, config %d bytes:", info.frameLength, info.nDelay, info.confSize);
  for (unsigned i = 0; i < info.confSize; i++) fprintf(stderr, " %02x", info.confBuf[i]);
  fprintf(stderr, "\n");
  int n = info.frameLength * ch; short *in = malloc(n * 2); unsigned char out[1 << 16];
  for (;;) {
    int got = fread(in, 2, n, stdin);
    AACENC_BufDesc ib = {0}, ob = {0}; AACENC_InArgs ia = {0}; AACENC_OutArgs oa = {0};
    void *ip = in, *op = out; int iid = IN_AUDIO_DATA, isz = got * 2, iel = 2, oid = OUT_BITSTREAM_DATA, osz = sizeof out, oel = 1;
    ib.numBufs = 1; ib.bufs = &ip; ib.bufferIdentifiers = &iid; ib.bufSizes = &isz; ib.bufElSizes = &iel;
    ob.numBufs = 1; ob.bufs = &op; ob.bufferIdentifiers = &oid; ob.bufSizes = &osz; ob.bufElSizes = &oel;
    ia.numInSamples = got > 0 ? got : -1;
    AACENC_ERROR r = aacEncEncode(e, &ib, &ob, &ia, &oa);
    if (r == AACENC_ENCODE_EOF) break;
    if (r != AACENC_OK) return 4;
    fwrite(out, 1, oa.numOutBytes, stdout);
  }
  return 0;
}

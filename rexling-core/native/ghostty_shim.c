// Public libghostty-vt C ABI only. The Rust-facing ABI is deliberately small.
#include <ghostty/vt.h>
#include <stdlib.h>
#include <string.h>

typedef void (*ApcFn)(void *, uint8_t, const uint8_t *, size_t);
// Resolved fields for just this callback. The borrowed cluster and URI
// have separate lengths and are copied before the next column is selected.
typedef struct {
  uint32_t flags, underline_color;
  uint16_t x, y;
  GhosttyColorRgb foreground, background;
  uint8_t width, underline_style;
} RpCell;
_Static_assert(sizeof(GhosttyColorRgb)==3 && sizeof(RpCell)==20, "resolved cell layout");
typedef void (*CellFn)(void *, const RpCell *, const uint32_t *, size_t, const uint8_t *, size_t);
typedef struct {
  uint32_t codepoint;
  uint16_t repeat;
  uint8_t width;
} RpGlyphRun;
// Verified prefix metadata in two words. The first has the native
// byte representation of { uint16_t columns; uint8_t fg[3], bg[3]; }.
typedef struct {
  uint32_t flags;
  uint16_t y,len;
} RpBatch;
_Static_assert(sizeof(RpBatch)==8,"plain batch layout");
typedef void (*PlainFn)(void *,const uint8_t *,uint64_t,RpBatch,const RpGlyphRun *,size_t);
static inline uint64_t prefix_word(uint64_t colors,uint16_t columns) {
  memcpy(&colors,&columns,sizeof(columns));
  return colors;
}
typedef struct {
  uint16_t columns, rows, cursor_x, cursor_y;
  uint8_t cursor_visible, foreground[3], background[3];
  uint64_t scroll_total, scroll_offset, scroll_visible;
  uint8_t input_flags;
  uint16_t overscan_above, overscan_below;
  uint8_t cursor_style, cursor_blinking, cursor_has_position;
} RpFrame;
/* Spare rows above and below the viewport for smooth sub-line scrolling. */
#define RP_OVERSCAN 16
// Only cache pure ghostty_cell_get results for single codepoints.
// Style and URI must still be queried at the current position.
typedef struct {
  uint32_t codepoint;
  uint8_t width;
  bool valid, linked;
  // For unlinked width-one codepoints: 1..127 is printable as a
  // byte, -1 is a blank. Zero includes all cold and unsupported slots.
  int8_t ascii;
} RpGlyph;
typedef struct {
  GhosttyTerminal terminal;
  GhosttySnapshotDecoder snapshot;
  const uint8_t *snapshot_bytes;
  size_t snapshot_len, snapshot_offset;
  GhosttyRenderState render;
  GhosttyRenderStateRowIterator rows;
  GhosttyRenderStateRowCells cells;
  GhosttyRenderStateImageIterator images;
  GhosttyMouseEncoder mouse_encoder;
  GhosttyMouseEvent mouse_event;
  uint32_t mouse_cw,mouse_ch;
  uint16_t mouse_cols,mouse_rows;
  bool mouse_held;
  // Keep the full keys and the pure decoded fields in parallel.
  // Both arrays have native eight-byte strides. The zero-initialized
  // fields cannot yield a valid hit (even for a zero raw value).
  GhosttyCell plain_key[128];
  RpGlyph plain[128];
  GhosttyCell styled_key[64];
  RpGlyph styled[64];
  ApcFn callback;
  void *userdata;
  uint64_t render_hold_generation;
  bool semantic_seen, semantic_accepting, semantic_scanned, semantic_metadata;
} RpTerminal;

void rp_free(RpTerminal *t) {
  if (!t) return;
  ghostty_mouse_event_free(t->mouse_event);
  ghostty_mouse_encoder_free(t->mouse_encoder);
  ghostty_render_state_image_iterator_free(t->images);
  ghostty_render_state_row_cells_free(t->cells);
  ghostty_render_state_row_iterator_free(t->rows);
  ghostty_render_state_free(t->render);
  ghostty_snapshot_decoder_free(t->snapshot);
  ghostty_terminal_free(t->terminal);
  free(t);
}
static void unknown(GhosttyTerminal terminal, void *userdata,
                    const GhosttyTerminalUnknownSequence *sequence) {
  (void)terminal;
  RpTerminal *t = userdata;
  if (sequence->tag == GHOSTTY_TERMINAL_UNKNOWN_SEQUENCE_APC &&
      !sequence->value.apc.truncated && t->callback) {
    GhosttyString s = sequence->value.apc.content;
    t->callback(t->userdata, 0, (const uint8_t *)s.ptr, s.len);
  }
}
// libghostty decodes OSC 52; only bounded UTF-8 text is forwarded to Android.
static void clipboard_write(GhosttyTerminal terminal,void *userdata,const GhosttyClipboardWrite *write) {
  (void)terminal;RpTerminal *t=userdata;
  GhosttyClipboardWriteReply reply={.result=GHOSTTY_CLIPBOARD_WRITE_RESULT_UNSUPPORTED};
  for(size_t i=0;t->callback && i<write->contents_len;i++) {
    const GhosttyClipboardContent *content=&write->contents[i];
    if(content->mime.len==10 && memcmp(content->mime.ptr,"text/plain",10)==0 && content->data.len<=262144) {
      t->callback(t->userdata,1,(const uint8_t *)content->data.ptr,content->data.len);
      reply.result=GHOSTTY_CLIPBOARD_WRITE_RESULT_SUCCESS;break;
    }
  }
  // Read callbacks are intentionally not registered: remote clipboard reads are denied.
  write->reply(write,&reply);
}
static void semantic_prompt(GhosttyTerminal terminal,void *userdata,const GhosttyTerminalSemanticPrompt *event) {
  (void)terminal;
  RpTerminal *t=userdata;t->semantic_seen=true;
  switch(event->kind) {
    case GHOSTTY_SEMANTIC_PROMPT_INPUT_START:t->semantic_accepting=true;break;
    case GHOSTTY_SEMANTIC_PROMPT_OUTPUT_START:
    case GHOSTTY_SEMANTIC_PROMPT_COMMAND_END:t->semantic_accepting=false;break;
    case GHOSTTY_SEMANTIC_PROMPT_PROMPT_START:
      if(event->prompt_kind==GHOSTTY_SEMANTIC_PROMPT_PROMPT_PRIMARY)t->semantic_accepting=false;
      break;
    default:break;
  }
}
static void render_hold(GhosttyTerminal terminal, void *userdata, bool held) {
  (void)terminal;
  RpTerminal *t=userdata;
  if(held)t->render_hold_generation++;
}
int rp_render_hold_state(RpTerminal *t,uint8_t *held,uint64_t *generation) {
  GhosttyTerminalModeConfig mode={.mode=GHOSTTY_MODE_SYNCHRONIZED_OUTPUT};
  int r=ghostty_terminal_get(t->terminal,GHOSTTY_TERMINAL_DATA_MODE,&mode);
  *held=mode.value?1:0;*generation=t->render_hold_generation;
  return r;
}
/* Room for a full-screen picture twice over: a streamed frame in motion and the exact tiles replacing it. */
#define RP_IMAGE_LIMIT (32ull * 1024 * 1024)
// Each lane is independent. Four signed halfwords contain every PNG
// Paeth intermediate; the absent fourth channel in RGB stays zero.
// See paeth() in graphics.rs for the threshold proof and fallback.
// Four-byte RGB loads are used only when there is another complete
// pixel in the row. Discard that extra byte and always store exactly
// the requested channels, including the last RGB pixel.
#if (defined(__clang__) && __clang_major__ >= 9) || (!defined(__clang__) && defined(__GNUC__) && __GNUC__ >= 9)
#define RP_PNG_VECTOR
typedef uint8_t RpBytes4 __attribute__((vector_size(4)));
typedef int16_t RpWide4 __attribute__((vector_size(8)));
static inline RpWide4 png_pixel(const uint8_t *p,size_t channels,bool more) {
  RpBytes4 value;
  if(channels==4 || more) {
    memcpy(&value,p,4);
    if(channels==3)value[3]=0;
  } else {
    value=(RpBytes4){p[0],p[1],p[2],0};
  }
  return __builtin_convertvector(value,RpWide4);
}
// Count the exact leading zeros in a bounded residual span. Unlike a
// group probe, a word can end in the middle of an RGB triplet; round
// down only after finding the first changed byte.
static inline size_t png_zero_bytes(const uint8_t *delta,size_t len) {
  size_t i=0;
  while(len-i>=8) {
    uint64_t word;
    memcpy(&word,delta+i,8);
    if(word) {
#if defined(__BYTE_ORDER__) && __BYTE_ORDER__ == __ORDER_LITTLE_ENDIAN__
      return i+(size_t)__builtin_ctzll(word)/8;
#else
      break;
#endif
    }
    i+=8;
  }
  while(i<len && !delta[i])i++;
  return i;
}
static inline void png_paeth_span(uint8_t *row,const uint8_t *delta,size_t count,
                                  size_t channels,size_t group) {
  RpWide4 a={0}, c={0};
  while(count) {
    // Equal left and upper-left imply Up even when the residual
    // changes in the first pixel or only a partial group remains.
    if(memcmp(&a,&c,sizeof(a))==0) {
      size_t skip=png_zero_bytes(delta,count*channels)/channels;
      if(skip==count)return;
      row+=skip*channels;
      delta+=skip*channels;
      count-=skip;
      c=png_pixel(row,channels,count>1);
      a=(c+png_pixel(delta,channels,count>1))&255;
      for(size_t k=0;k<channels;k++)row[k]=(uint8_t)a[k];
      row+=channels;
      delta+=channels;
      count--;
      continue;
    }
    size_t n=count<group?count:group;
    if(n==group) {
      uint32_t mask=0;
      for(size_t i=0;i<group*channels;i+=4) {
        uint32_t word;
        memcpy(&word,delta+i,4);
        mask|=word;
      }
      if(mask==0) {
        RpBytes4 value=__builtin_convertvector(c,RpBytes4);
        if(!memcmp(row,&value,channels) &&
           !memcmp(row,row+channels,(group-1)*channels)) {
          // The upper pixels stay constant; repeat left.
          for(size_t j=0;j<group;j++) {
            for(size_t k=0;k<channels;k++)row[j*channels+k]=(uint8_t)a[k];
          }
          row+=n*channels;
          delta+=n*channels;
          count-=n;
          continue;
        }
      }
    }
    for(size_t i=0;i<n;i++) {
      RpWide4 b=png_pixel(row,channels,count-i>1);
      RpWide4 d=png_pixel(delta,channels,count-i>1);
      RpWide4 swap=(a^b)&(a>b);
      RpWide4 lo=a^swap, hi=b^swap, t=3*c-(a+b);
      // The corner wins strictly inside the two cutoffs. An endpoint
      // wins each tie (when both tests tie the endpoints are equal).
      RpWide4 after=(t>lo), before=(hi>t);
      RpWide4 pred=(~after&hi)|(~before&lo)|(after&before&c);
      a=(pred+d)&255;
      c=b;
      RpBytes4 result=__builtin_convertvector(a,RpBytes4);
      for(size_t j=0;j<channels;j++)row[j]=result[j];
      row+=channels;
      delta+=channels;
    }
    count-=n;
  }
}
#endif
bool rp_png_paeth(uint8_t *row,const uint8_t *delta,size_t count,size_t channels) {
#ifdef RP_PNG_VECTOR
  if(channels==4)png_paeth_span(row,delta,count,4,8);
  else if(channels==3)png_paeth_span(row,delta,count,3,4);
  else return false;
  return true;
#else
  return false;
#endif
}
// Three unaligned 16-byte loads cover sixteen RGB pixels with no redundant
// loads and no reads outside a full 48-byte source block. The caller
// checks SSSE3 before entering the x86_64 implementation.
#if (defined(__clang__) && __clang_major__ >= 9) || (!defined(__clang__) && defined(__GNUC__) && __GNUC__ >= 12)
typedef uint8_t RpBytes16 __attribute__((vector_size(16)));
// Two bytewise additions scan four deltas modulo 256. For RGB
// only the low 12 bytes are final, so advance in steps of 12. Both
// full loads and stores stay in the row. A following group or the
// scalar tail always replaces the spare bytes, without reading them.
static inline RpBytes16 prefix4(RpBytes16 d,size_t channels) {
  const RpBytes16 zero={0};
  if(channels==3) {
    d+=__builtin_shufflevector(zero,d,0,1,2,16,17,18,19,20,21,22,23,24,25,26,27,28);
    return d+__builtin_shufflevector(zero,d,0,1,2,3,4,5,16,17,18,19,20,21,22,23,24,25);
  }
  d+=__builtin_shufflevector(zero,d,0,1,2,3,16,17,18,19,20,21,22,23,24,25,26,27);
  return d+__builtin_shufflevector(zero,d,0,1,2,3,4,5,6,7,16,17,18,19,20,21,22,23);
}
static inline RpBytes16 carry4(RpBytes16 v,size_t channels) {
  if(channels==3)return __builtin_shufflevector(v,v,9,10,11,9,10,11,9,10,11,9,10,11,9,10,11,9);
  return __builtin_shufflevector(v,v,12,13,14,15,12,13,14,15,12,13,14,15,12,13,14,15);
}
static inline void sub_span(uint8_t *restrict row,const uint8_t *restrict delta,
                            size_t bytes,size_t channels) {
  const size_t step=4*channels;
  RpBytes16 carry={0};
  while(bytes>=step+16) {
    RpBytes16 first,second;
    memcpy(&first,delta,16);
    memcpy(&second,delta+step,16);
    first=prefix4(first,channels)+carry;
    second=prefix4(second,channels)+carry4(first,channels);
    memcpy(row,&first,16);
    memcpy(row+step,&second,16);
    carry=carry4(second,channels);
    row+=2*step;
    delta+=2*step;
    bytes-=2*step;
  }
  for(size_t i=0;i<bytes;i++) {
    size_t lane=i%channels;
    carry[lane]+=delta[i];
    row[i]=carry[lane];
  }
}
#if defined(__x86_64__)
__attribute__((target("ssse3")))
#endif
bool rp_sub_row(uint8_t *row,const uint8_t *delta,size_t bytes,size_t channels) {
  if(channels==3)sub_span(row,delta,bytes,3);
  else if(channels==4)sub_span(row,delta,bytes,4);
  else return false;
  return true;
}
static inline RpBytes16 rgb_widen(RpBytes16 v,bool last) {
  const RpBytes16 alpha={0,0,0,255,0,0,0,255,0,0,0,255,0,0,0,255};
  // The last four pixels already occupy bytes 4..16 of the third
  // load. Select them in place rather than aligning a fourth window.
  if(last)return alpha|__builtin_shufflevector(v,v,4,5,6,0,7,8,9,0,10,11,12,0,13,14,15,0);
  return alpha|__builtin_shufflevector(v,v,0,1,2,0,3,4,5,0,6,7,8,0,9,10,11,0);
}
#if defined(__x86_64__)
__attribute__((target("ssse3")))
#endif
bool rp_expand_rgb(const uint8_t *restrict src,uint8_t *restrict dst,size_t blocks) {
  for(size_t i=0;i<blocks;i++) {
    RpBytes16 a,b,c;
    memcpy(&a,src,16);
    memcpy(&b,src+16,16);
    memcpy(&c,src+32,16);
    RpBytes16 result[4]={
      rgb_widen(a,false),
      rgb_widen(__builtin_shufflevector(a,b,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27),false),
      rgb_widen(__builtin_shufflevector(b,c,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23),false),
      rgb_widen(c,true),
    };
    memcpy(dst,result,sizeof(result));
    src+=48;
    dst+=64;
  }
  return true;
}
#else
bool rp_sub_row(uint8_t *row,const uint8_t *delta,size_t bytes,size_t channels) {
  return false;
}
bool rp_expand_rgb(const uint8_t *src,uint8_t *dst,size_t blocks) {
  return false;
}
#endif
// Import disjoint complete RGBA blocks. Named vectors keep the copy and
// alpha reduction together without temporary arrays on the stack.
bool rp_copy_rgba(const uint8_t *restrict src,uint8_t *restrict dst,size_t blocks) {
  uint32_t mask=UINT32_MAX;
#ifdef RP_PNG_VECTOR
  // Both the source and the fresh allocation are byte buffers. Use
  // byte alignment and permit aliasing any object representation.
  typedef uint32_t Words __attribute__((vector_size(16),aligned(1),may_alias));
  const Words full={UINT32_MAX,UINT32_MAX,UINT32_MAX,UINT32_MAX};
  Words w=full,x=full,y=full,z=full;
  for(size_t i=0;i<blocks;i++) {
    const Words a=*(const Words *)src,b=*(const Words *)(src+16);
    const Words c=*(const Words *)(src+32),d=*(const Words *)(src+48);
    w&=a;x&=b;y&=c;z&=d;
    *(Words *)dst=a;
    *(Words *)(dst+16)=b;
    *(Words *)(dst+32)=c;
    *(Words *)(dst+48)=d;
    src+=64;
    dst+=64;
  }
  Words all=(w&x)&(y&z);
  mask=all[0]&all[1]&all[2]&all[3];
#else
  for(size_t i=0;i<blocks*16;i++) {
    uint32_t pixel;
    memcpy(&pixel,src+i*4,4);
    memcpy(dst+i*4,&pixel,4);
    mask&=pixel;
  }
#endif
  uint8_t bytes[4];
  memcpy(bytes,&mask,4);
  return bytes[3]==255;
}
int rp_graphics_init(GhosttySysDecodePngFn decode) {
  return ghostty_sys_set(GHOSTTY_SYS_OPT_DECODE_PNG, (const void *)decode);
}
uint8_t *rp_graphics_alloc(const GhosttyAllocator *allocator,size_t len) {
  return ghostty_alloc(allocator,len);
}
void rp_graphics_free(const GhosttyAllocator *allocator,uint8_t *ptr,size_t len) {
  if(ptr) ghostty_free(allocator,ptr,len);
}
static int configure(RpTerminal *t) {
  size_t limit = 65536;
  // Match a graphical terminal default. libghostty preserves explicit
  // DECSCUSR styles when this is set after restoring a snapshot.
  bool cursor_blink=true;
  int r = ghostty_terminal_set(t->terminal, GHOSTTY_TERMINAL_OPT_USERDATA, t);
  if(r==0)r=ghostty_terminal_set(t->terminal,GHOSTTY_TERMINAL_OPT_DEFAULT_CURSOR_BLINK,&cursor_blink);
  if(r==0)r=ghostty_terminal_set(t->terminal,GHOSTTY_TERMINAL_OPT_CLIPBOARD_WRITE,(const void *)clipboard_write);
  if(r==0)r=ghostty_terminal_set(t->terminal,GHOSTTY_TERMINAL_OPT_RENDER_HOLD,(const void *)render_hold);
  if(r==0)r=ghostty_terminal_set(t->terminal,GHOSTTY_TERMINAL_OPT_SEMANTIC_PROMPT,(const void *)semantic_prompt);
  if (r == 0) r = ghostty_terminal_set(t->terminal,
      GHOSTTY_TERMINAL_OPT_UNKNOWN_SEQUENCE, (const void *)unknown);
  if (r == 0) r = ghostty_terminal_set(t->terminal,
      GHOSTTY_TERMINAL_OPT_UNKNOWN_MAX_BYTES, &limit);
  if (r == 0) r = ghostty_terminal_set(t->terminal,
      GHOSTTY_TERMINAL_OPT_CONTINUATION_MAX_BYTES, &limit);
  uint64_t image_limit=RP_IMAGE_LIMIT;
  bool remote=false;
  if(r==0)r=ghostty_terminal_set(t->terminal,GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_STORAGE_LIMIT,&image_limit);
  // A remote terminal must never read files or shared memory on this phone.
  if(r==0)r=ghostty_terminal_set(t->terminal,GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_FILE,&remote);
  if(r==0)r=ghostty_terminal_set(t->terminal,GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_SHARED_MEM,&remote);
  if(r==0)r=ghostty_terminal_set(t->terminal,GHOSTTY_TERMINAL_OPT_KITTY_IMAGE_MEDIUM_TEMP_FILE,NULL);
  uint16_t cols=0,rows=0;uint32_t pixel_width=0,pixel_height=0;
  if(r==0)r=ghostty_terminal_get(t->terminal,GHOSTTY_TERMINAL_DATA_COLS,&cols);
  if(r==0)r=ghostty_terminal_get(t->terminal,GHOSTTY_TERMINAL_DATA_ROWS,&rows);
  if(r==0)r=ghostty_terminal_get(t->terminal,GHOSTTY_TERMINAL_DATA_WIDTH_PX,&pixel_width);
  if(r==0)r=ghostty_terminal_get(t->terminal,GHOSTTY_TERMINAL_DATA_HEIGHT_PX,&pixel_height);
  if(r==0 && (!pixel_width || !pixel_height))r=ghostty_terminal_resize(t->terminal,cols,rows,8,16);
  const GhosttyTerminalData defaults[] = {GHOSTTY_TERMINAL_DATA_COLOR_FOREGROUND_DEFAULT,
      GHOSTTY_TERMINAL_DATA_COLOR_BACKGROUND_DEFAULT};
  const GhosttyTerminalOption color_options[] = {GHOSTTY_TERMINAL_OPT_COLOR_FOREGROUND,
      GHOSTTY_TERMINAL_OPT_COLOR_BACKGROUND};
  for (int i=0; r==0 && i<2; i++) {
    GhosttyColorRgb value;
    int present=ghostty_terminal_get(t->terminal,defaults[i],&value);
    if (present==GHOSTTY_NO_VALUE) {
      value=(GhosttyColorRgb){i==0?255:0,i==0?255:0,i==0?255:0};
      r=ghostty_terminal_set(t->terminal,color_options[i],&value);
    } else if(present!=0) r=present;
  }
  // No WRITE_PTY callback: the server's canonical terminal answers queries.
  if (r == 0) r = ghostty_render_state_new(NULL, &t->render);
  GhosttyRenderStateOverscan overscan={.above=RP_OVERSCAN,.below=RP_OVERSCAN};
  if (r == 0) r = ghostty_render_state_set(t->render, GHOSTTY_RENDER_STATE_OPT_OVERSCAN, &overscan);
  if (r == 0) r = ghostty_render_state_row_iterator_new(NULL, &t->rows);
  if (r == 0) r = ghostty_render_state_row_cells_new(NULL, &t->cells);
  return r;
}
int rp_new(uint16_t cols, uint16_t rows, RpTerminal **out) {
  *out = NULL;
  RpTerminal *t = calloc(1, sizeof(*t));
  if (!t) return GHOSTTY_OUT_OF_MEMORY;
  int r = ghostty_terminal_new(NULL, &t->terminal, cols, rows);
  if (r == 0) r = configure(t);
  if (r != 0) { rp_free(t); return r; }
  *out = t;
  return 0;
}
int rp_decode(const uint8_t *bytes, size_t len, RpTerminal **out, size_t *offset) {
  *out = NULL;
  RpTerminal *t = calloc(1, sizeof(*t));
  if (!t) return GHOSTTY_OUT_OF_MEMORY;
  GhosttySnapshotDecoder decoder = NULL;
  int r = ghostty_snapshot_decoder_new_buf(NULL, &decoder, bytes, len);
  uint64_t image_limit=RP_IMAGE_LIMIT;
  if(r==0)r=ghostty_snapshot_decoder_set(decoder,GHOSTTY_SNAPSHOT_DECODER_OPT_KITTY_IMAGE_STORAGE_LIMIT,&image_limit);
  if (r == 0) r = ghostty_snapshot_decoder_decode(decoder, &t->terminal);
  if (r == 0) r = ghostty_snapshot_decoder_get(decoder,
      GHOSTTY_SNAPSHOT_DECODER_DATA_SOURCE_OFFSET, offset);
  ghostty_snapshot_decoder_free(decoder);
  if (r == 0) r = configure(t);
  if (r != 0) { rp_free(t); return r; }
  *out = t;
  return 0;
}
/* Each call receives a complete framed decoder operation. The reader never
 * retains a Rust slice between calls and must not encounter network starvation. */
static bool snapshot_read(void *userdata,uint8_t *buffer,size_t capacity,size_t *read) {
  RpTerminal *t=userdata;
  size_t remaining=t->snapshot_len-t->snapshot_offset;
  if(!remaining) return false;
  *read=remaining<capacity?remaining:capacity;
  memcpy(buffer,t->snapshot_bytes+t->snapshot_offset,*read);
  t->snapshot_offset+=*read;
  return true;
}
static void snapshot_input(RpTerminal *t,const uint8_t *bytes,size_t len) {
  t->snapshot_bytes=bytes;t->snapshot_len=len;t->snapshot_offset=0;
}
static void snapshot_input_end(RpTerminal *t,size_t *consumed) {
  *consumed=t->snapshot_offset;
  t->snapshot_bytes=NULL;t->snapshot_len=0;t->snapshot_offset=0;
}
int rp_decode_ready(const uint8_t *bytes,size_t len,RpTerminal **out,size_t *consumed) {
  *out=NULL;*consumed=0;
  RpTerminal *t=calloc(1,sizeof(*t));
  if(!t)return GHOSTTY_OUT_OF_MEMORY;
  snapshot_input(t,bytes,len);
  GhosttyReader reader={.read=snapshot_read,.userdata=t};
  int r=ghostty_snapshot_decoder_new(NULL,&t->snapshot,reader);
  uint64_t image_limit=RP_IMAGE_LIMIT;
  if(r==0)r=ghostty_snapshot_decoder_set(t->snapshot,GHOSTTY_SNAPSHOT_DECODER_OPT_KITTY_IMAGE_STORAGE_LIMIT,&image_limit);
  if(r==0)r=ghostty_snapshot_decoder_ready(t->snapshot,&t->terminal);
  snapshot_input_end(t,consumed);
  if(r==0)r=configure(t);
  if(r!=0){rp_free(t);return r;}
  *out=t;return 0;
}
int rp_decode_next(RpTerminal *t,const uint8_t *bytes,size_t len,size_t *consumed,uint8_t *finished) {
  *consumed=0;*finished=0;
  if(!t->snapshot)return GHOSTTY_INVALID_VALUE;
  snapshot_input(t,bytes,len);
  int r=ghostty_snapshot_decoder_next(t->snapshot);
  snapshot_input_end(t,consumed);
  if(r==GHOSTTY_NO_VALUE){*finished=1;r=0;}
  if(r!=0 || *finished){ghostty_snapshot_decoder_free(t->snapshot);t->snapshot=NULL;}
  return r;
}
// Accepted bytes are 0x20..0x7f. None can end APC/SOS/PM, even if a
// previous write split an introducer or left a control string pending.
// With every high bit clear, the first byte below 0x20 borrows and
// sets its high bit, independent of byte order.
static inline bool vt_text_word(uint64_t word) {
  return !((word|(word-UINT64_C(0x2020202020202020)))&UINT64_C(0x8080808080808080));
}
static inline bool no_apc_end(RpTerminal *t,const uint8_t *bytes,size_t len) {
  // At most two whole words, overlapping for partial lengths. Allow
  // one leading ESC only when it cannot end a pending control string.
  if(!len || len>16)return false;
  bool esc=bytes[0]==0x1b;
  bytes+=esc;
  len-=esc;
  if(len>=8) {
    uint64_t first,last;
    memcpy(&first,bytes,8);
    memcpy(&last,bytes+len-8,8);
    if(!vt_text_word(first) || !vt_text_word(last))return false;
  } else if(len>=4) {
    uint32_t first,last;
    memcpy(&first,bytes,4);
    memcpy(&last,bytes+len-4,4);
    if(!vt_text_word(first|((uint64_t)last<<32)))return false;
  } else {
    for(size_t i=0;i<len;i++)if(bytes[i]<0x20 || bytes[i]>=0x80)return false;
  }
  if(!esc)return true;
  bool ground=false;
  return ghostty_terminal_get(t->terminal,GHOSTTY_TERMINAL_DATA_VT_GROUND,&ground)==0 && ground;
}
typedef struct { const uint8_t *bytes; size_t len; } RpTail;
typedef struct { size_t consumed; int status; } RpProgress;
RpProgress rp_write(RpTerminal *t,const uint8_t *bytes,size_t len,
                    const RpTail *tail,ApcFn callback,void *userdata) {
  t->callback = callback;
  t->userdata = userdata;
  if(!tail && no_apc_end(t,bytes,len)) {
    // Same parser and callbacks, with no possible requested boundary.
    ghostty_terminal_vt_write(t->terminal,bytes,len);
    t->callback=NULL;
    t->userdata=NULL;
    return (RpProgress){len,0};
  }
  GhosttyTerminalWriteStop stop = GHOSTTY_INIT_SIZED(GhosttyTerminalWriteStop);
  int r = ghostty_terminal_vt_write_until(t->terminal, bytes, len,
      GHOSTTY_TERMINAL_BOUNDARY_APC_END, &stop);
  size_t offset=0;
  // Process a retained suffix and fresh input as one callback batch.
  // Never read from the second slice if the first reached an APC end.
  if(r==GHOSTTY_NO_VALUE && tail) {
    offset=len;
    r=ghostty_terminal_vt_write_until(t->terminal,tail->bytes,tail->len,
        GHOSTTY_TERMINAL_BOUNDARY_APC_END,&stop);
  }
  t->callback = NULL;
  t->userdata = NULL;
  return (RpProgress){offset+stop.consumed,r==GHOSTTY_NO_VALUE ? 0 : r};
}
int rp_resize(RpTerminal *t, uint16_t cols, uint16_t rows, uint32_t cw, uint32_t ch) {
  return ghostty_terminal_resize(t->terminal, cols, rows, cw, ch);
}
int rp_color(RpTerminal *t, int which, const uint8_t *rgb) {
  const GhosttyTerminalOption options[] = {GHOSTTY_TERMINAL_OPT_COLOR_FOREGROUND,
      GHOSTTY_TERMINAL_OPT_COLOR_BACKGROUND, GHOSTTY_TERMINAL_OPT_COLOR_CURSOR,
      GHOSTTY_TERMINAL_OPT_COLOR_PALETTE};
  if (which < 0 || which > 3) return GHOSTTY_INVALID_VALUE;
  GhosttyColorRgb color;
  // RenderState only updates fg/bg together when both defaults are set.
  // These are Ghostty RenderState.empty's built-in fallback colors.
  const uint8_t fallback[3] = {which == 0 ? 255 : 0, which == 0 ? 255 : 0, which == 0 ? 255 : 0};
  if (!rgb && which < 2) rgb = fallback;
  if (rgb) { color.r=rgb[0]; color.g=rgb[1]; color.b=rgb[2]; }
  return ghostty_terminal_set(t->terminal, options[which], rgb ? &color : NULL);
}
int rp_palette(RpTerminal *t, uint8_t index, const uint8_t *rgb) {
  GhosttyColorRgb palette[256];
  int r = ghostty_terminal_get(t->terminal, GHOSTTY_TERMINAL_DATA_COLOR_PALETTE_DEFAULT, palette);
  if (r != 0) return r;
  palette[index] = (GhosttyColorRgb){rgb[0],rgb[1],rgb[2]};
  return ghostty_terminal_set(t->terminal, GHOSTTY_TERMINAL_OPT_COLOR_PALETTE, palette);
}
int rp_text(RpTerminal *t, uint8_t **out, size_t *len) {
  GhosttyFormatter formatter = NULL;
  int r = ghostty_formatter_terminal_new(NULL, &formatter, t->terminal);
  if (r == 0) r = ghostty_formatter_format_alloc(formatter, NULL, out, len);
  ghostty_formatter_free(formatter);
  return r;
}
static int screen_ref(RpTerminal *t,uint16_t x,uint32_t y,GhosttyGridRef *ref) {
  GhosttyPoint point={.tag=GHOSTTY_POINT_TAG_SCREEN,.value.coordinate={.x=x,.y=y}};
  return ghostty_terminal_grid_ref(t->terminal,point,ref);
}
static int format_selection(RpTerminal *t,const GhosttySelection *selection,bool trim,uint8_t **out,size_t *len) {
  GhosttyFormatter formatter=NULL;bool unwrap=true;
  int r=ghostty_formatter_terminal_new(NULL,&formatter,t->terminal);
  if(r==0)r=ghostty_formatter_set(formatter,GHOSTTY_FORMATTER_OPT_SELECTION,selection);
  if(r==0)r=ghostty_formatter_set(formatter,GHOSTTY_FORMATTER_OPT_UNWRAP,&unwrap);
  if(r==0)r=ghostty_formatter_set(formatter,GHOSTTY_FORMATTER_OPT_TRIM,&trim);
  if(r==0)r=ghostty_formatter_format_alloc(formatter,NULL,out,len);
  ghostty_formatter_free(formatter);return r;
}
static int append_command(uint8_t **buffer,size_t *size,const uint8_t *text,size_t len) {
  if(len>262144-*size)return GHOSTTY_LIMIT_EXCEEDED;
  if(!len)return 0;
  uint8_t *next=realloc(*buffer,*size+len);if(!next)return GHOSTTY_OUT_OF_MEMORY;
  memcpy(next+*size,text,len);*buffer=next;*size+=len;return 0;
}
// Selection derives from libghostty semantic cells, never from prompt-looking text.
int rp_command_text(RpTerminal *t,uint16_t col,uint16_t row,int output,uint8_t **out,size_t *len) {
  *out=NULL;*len=0;uint16_t cols=0;GhosttyTerminalScreen screen;
  int r=ghostty_terminal_get(t->terminal,GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN,&screen);
  if(r!=0)return r;if(screen!=GHOSTTY_TERMINAL_SCREEN_PRIMARY)return GHOSTTY_NO_VALUE;
  r=ghostty_terminal_get(t->terminal,GHOSTTY_TERMINAL_DATA_COLS,&cols);if(r!=0)return r;
  GhosttyPoint viewport={.tag=GHOSTTY_POINT_TAG_VIEWPORT,.value.coordinate={.x=col,.y=row}};
  GhosttyGridRef ref={0};GhosttyPointCoordinate position={0};
  r=ghostty_terminal_grid_ref(t->terminal,viewport,&ref);if(r!=0)return r;
  r=ghostty_terminal_point_from_grid_ref(t->terminal,&ref,GHOSTTY_POINT_TAG_SCREEN,&position);if(r!=0)return r;
  uint32_t start=position.y;bool found=false;
  for(;;) {
    GhosttyGridRef current={0};GhosttyRow raw=0;GhosttyRowSemanticPrompt kind;bool continuation=false;
    r=screen_ref(t,0,start,&current);if(r!=0)return r;
    r=ghostty_grid_ref_row(&current,&raw);if(r!=0)return r;
    r=ghostty_row_get(raw,GHOSTTY_ROW_DATA_SEMANTIC_PROMPT,&kind);if(r!=0)return r;
    r=ghostty_row_get(raw,GHOSTTY_ROW_DATA_WRAP_CONTINUATION,&continuation);if(r!=0)return r;
    if(kind==GHOSTTY_ROW_SEMANTIC_PROMPT && !continuation) {found=true;break;}
    if(start==0)break;start--;
  }
  if(!found)return GHOSTTY_NO_VALUE;
  GhosttyTerminalScrollbar scrollbar={0};r=ghostty_terminal_get(t->terminal,GHOSTTY_TERMINAL_DATA_SCROLLBAR,&scrollbar);if(r!=0)return r;
  if(scrollbar.total>UINT32_MAX)return GHOSTTY_LIMIT_EXCEEDED;
  uint8_t *buffer=NULL;size_t size=0;bool input_seen=false;
  for(uint32_t y=start;y<scrollbar.total;y++) {
    GhosttyGridRef current={0};GhosttyRow raw=0;GhosttyRowSemanticPrompt kind;bool continuation=false,wrap=false;
    r=screen_ref(t,0,y,&current);if(r!=0)goto done;
    r=ghostty_grid_ref_row(&current,&raw);if(r!=0)goto done;
    r=ghostty_row_get(raw,GHOSTTY_ROW_DATA_SEMANTIC_PROMPT,&kind);if(r!=0)goto done;
    r=ghostty_row_get(raw,GHOSTTY_ROW_DATA_WRAP_CONTINUATION,&continuation);if(r!=0)goto done;
    r=ghostty_row_get(raw,GHOSTTY_ROW_DATA_WRAP,&wrap);if(r!=0)goto done;
    if(y>start && kind==GHOSTTY_ROW_SEMANTIC_PROMPT && !continuation)break;
    if(!output && y>start && kind==GHOSTTY_ROW_SEMANTIC_NONE && !continuation)break;
    bool row_input=false;
    for(uint16_t x=0;x<cols;x++) {
      GhosttyCell cell=0;GhosttyCellSemanticContent semantic;uint32_t codepoint=0;
      r=screen_ref(t,x,y,&current);if(r!=0)goto done;
      r=ghostty_grid_ref_cell(&current,&cell);if(r!=0)goto done;
      r=ghostty_cell_get(cell,GHOSTTY_CELL_DATA_SEMANTIC_CONTENT,&semantic);if(r!=0)goto done;
      r=ghostty_cell_get(cell,GHOSTTY_CELL_DATA_CODEPOINT,&codepoint);if(r!=0)goto done;
      if(output && semantic==GHOSTTY_CELL_SEMANTIC_OUTPUT && codepoint!=0) {
        GhosttySelection selection={0};r=ghostty_terminal_select_output(t->terminal,&current,&selection);
        if(r!=0)goto done;
        r=format_selection(t,&selection,true,out,len);goto done;
      }
      if(output || semantic!=GHOSTTY_CELL_SEMANTIC_INPUT || codepoint==0)continue;
      GhosttyTerminalSelectLineOptions options=GHOSTTY_INIT_SIZED(GhosttyTerminalSelectLineOptions);
      options.ref=current;options.semantic_prompt_boundary=true;
      GhosttySelection selection={0};r=ghostty_terminal_select_line(t->terminal,&options,&selection);if(r!=0)goto done;
      // Restrict each span to this physical row; join soft wraps ourselves and omit continuation prompts.
      GhosttyPointCoordinate first,last;
      r=ghostty_terminal_point_from_grid_ref(t->terminal,&selection.start,GHOSTTY_POINT_TAG_SCREEN,&first);if(r!=0)goto done;
      r=ghostty_terminal_point_from_grid_ref(t->terminal,&selection.end,GHOSTTY_POINT_TAG_SCREEN,&last);if(r!=0)goto done;
      if(first.y<y) {r=screen_ref(t,0,y,&selection.start);if(r!=0)goto done;}
      if(last.y>y) {r=screen_ref(t,cols-1,y,&selection.end);if(r!=0)goto done;last.x=cols-1;}
      uint8_t *part=NULL;size_t part_len=0;r=format_selection(t,&selection,false,&part,&part_len);
      if(r==0)r=append_command(&buffer,&size,part,part_len);
      ghostty_free(NULL,part,part_len);if(r!=0)goto done;
      input_seen=row_input=true;x=last.x;
    }
    if(!output && !wrap && (row_input || (input_seen && kind==GHOSTTY_ROW_SEMANTIC_PROMPT_CONTINUATION))) {
      r=append_command(&buffer,&size,(const uint8_t *)"\n",1);if(r!=0)goto done;
    }
  }
  if(output || !input_seen) {r=GHOSTTY_NO_VALUE;goto done;}
  if(size && buffer[size-1]=='\n')size--;
  if(size) { *out=ghostty_alloc(NULL,size);if(!*out) {r=GHOSTTY_OUT_OF_MEMORY;goto done;}memcpy(*out,buffer,size); }
  *len=size;r=0;
done:
  free(buffer);return r;
}
int rp_encode(RpTerminal *t, uint8_t **out, size_t *len) {
  return ghostty_snapshot_encode_alloc(t->terminal, NULL, out, len);
}
void rp_bytes_free(uint8_t *bytes, size_t len) { ghostty_free(NULL, bytes, len); }

void rp_scroll(RpTerminal *t, int32_t lines, int bottom) {
  GhosttyTerminalScrollViewport behavior = {0};
  behavior.tag = bottom ? GHOSTTY_TERMINAL_SCROLL_VIEWPORT_BOTTOM : GHOSTTY_TERMINAL_SCROLL_VIEWPORT_DELTA;
  behavior.value.delta = lines;
  ghostty_terminal_scroll_viewport(t->terminal, behavior);
}
void rp_scroll_prompts(RpTerminal *t,int32_t prompts) {
  GhosttyTerminalScrollViewport behavior={.tag=GHOSTTY_TERMINAL_SCROLL_VIEWPORT_DELTA_PROMPT,.value.delta_prompt=prompts};
  ghostty_terminal_scroll_viewport(t->terminal,behavior);
}
int rp_input_flags(RpTerminal *t, uint8_t *flags) {
  bool mouse=false,at_prompt=false;
  GhosttyTerminalScreen screen=GHOSTTY_TERMINAL_SCREEN_PRIMARY;
  GhosttyTerminalModeConfig alt={.mode=GHOSTTY_MODE_MOUSE_ALTERNATE_SCROLL},cursor={.mode=GHOSTTY_MODE_CURSOR_KEYS};
  int r=ghostty_terminal_get(t->terminal,GHOSTTY_TERMINAL_DATA_MOUSE_TRACKING,&mouse);
  if(r==0) r=ghostty_terminal_get(t->terminal,GHOSTTY_TERMINAL_DATA_ACTIVE_SCREEN,&screen);
  if(r==0) r=ghostty_terminal_get(t->terminal,GHOSTTY_TERMINAL_DATA_MODE,&alt);
  if(r==0) r=ghostty_terminal_get(t->terminal,GHOSTTY_TERMINAL_DATA_MODE,&cursor);
  if(r==0)r=ghostty_terminal_get(t->terminal,GHOSTTY_TERMINAL_DATA_CURSOR_AT_PROMPT,&at_prompt);
  bool accepting=at_prompt && (!t->semantic_seen || t->semantic_accepting);
  bool known=screen==GHOSTTY_TERMINAL_SCREEN_PRIMARY && (t->semantic_seen || t->semantic_metadata || at_prompt);
  *flags=(accepting?16:0)|(known?32:0)|(mouse?1:0)|(screen==GHOSTTY_TERMINAL_SCREEN_ALTERNATE?2:0)|(alt.value?4:0)|(cursor.value?8:0);
  return r;
}
/* phase: 0 press then release, 1 press, 2 release, 3 motion with the button held.
   x and y are pixels from the grid's top-left corner, in cells of cw by ch pixels. */
static int encode_pointer(RpTerminal *t,int button,int phase,float x,float y,uint32_t cw,uint32_t ch,char *out,size_t capacity,size_t *len) {
  uint16_t cols=0,rows=0;*len=0;
  int r=ghostty_terminal_get(t->terminal,GHOSTTY_TERMINAL_DATA_COLS,&cols);
  if(r==0) r=ghostty_terminal_get(t->terminal,GHOSTTY_TERMINAL_DATA_ROWS,&rows);
  if(r==0 && !t->mouse_encoder) r=ghostty_mouse_encoder_new(NULL,&t->mouse_encoder);
  if(r==0 && !t->mouse_event) r=ghostty_mouse_event_new(NULL,&t->mouse_event);
  if(r==0) {
    GhosttyMouseEncoder encoder=t->mouse_encoder;
    GhosttyMouseEvent event=t->mouse_event;
    // Motion deduplication stays disabled (TRACK_LAST_CELL defaults
    // to false). Always synchronize tracking and format before encoding.
    ghostty_mouse_encoder_set_from_terminal(encoder,t->terminal);
    if(cw==0) cw=1;
    if(ch==0) ch=1;
    float width=(float)cols*cw,height=(float)rows*ch;
    if(x<0) x=0;
    if(x>width-1) x=width-1;
    if(y<0) y=0;
    if(y>height-1) y=height-1;
    // set_from_terminal preserves both renderer size and button state.
    // Match every live input and remember only successfully applied options.
    if(t->mouse_cw!=cw || t->mouse_ch!=ch || t->mouse_cols!=cols || t->mouse_rows!=rows) {
      GhosttyMouseEncoderSize geometry=GHOSTTY_INIT_SIZED(GhosttyMouseEncoderSize);
      geometry.screen_width=cols*cw;geometry.screen_height=rows*ch;
      geometry.cell_width=cw;geometry.cell_height=ch;
      if(ghostty_mouse_encoder_set(encoder,GHOSTTY_MOUSE_ENCODER_OPT_SIZE,&geometry)!=0) {
        ghostty_mouse_encoder_set(encoder,GHOSTTY_MOUSE_ENCODER_OPT_SIZE,NULL);
        t->mouse_cw=0; // No valid geometry; retry even if the old size returns.
      } else {
        t->mouse_cw=cw;t->mouse_ch=ch;t->mouse_cols=cols;t->mouse_rows=rows;
      }
    }
    bool held=phase==3;
    if(t->mouse_held!=held &&
       ghostty_mouse_encoder_set(encoder,GHOSTTY_MOUSE_ENCODER_OPT_ANY_BUTTON_PRESSED,&held)==0)
      t->mouse_held=held;
    if(ghostty_mouse_event_set_button(event,(GhosttyMouseButton)button)!=0)
      ghostty_mouse_event_clear_button(event);
    ghostty_mouse_event_set_position(event,(GhosttyMousePosition){x,y});
    // With motion tracking state disabled, the two halves of an atomic
    // tap are independent. In the viewport, a reported SGR release
    // implies a press with the same button and coordinates (cell or
    // pixel). Only the final letter differs. The converse isn't true:
    // X10 tracking can report just the press, even in SGR format.
    if(phase==0 && t->mouse_cw && capacity>=128 &&
       x>=0 && y>=0 && x<=(float)(cols*cw) && y<=(float)(rows*ch)) {
      uint8_t release[64];
      size_t n=0;
      ghostty_mouse_event_set_action(event,GHOSTTY_MOUSE_ACTION_RELEASE);
      if(ghostty_mouse_encoder_encode(encoder,event,release,sizeof(release),&n)==0 &&
         n<=sizeof(release)) {
        if(n>=9 && release[0]=='\033' && release[1]=='[' && release[2]=='<' && release[n-1]=='m') {
          // First and last words cover short reports, including
          // overlapping bytes, without crossing either end.
          if(n<=16) {
            memcpy(out,release,8);
            memcpy(out+n-8,release+n-8,8);
            memcpy(out+n,release,8);
            memcpy(out+2*n-8,release+n-8,8);
          } else {
            memcpy(out,release,n);
            memcpy(out+n,release,n);
          }
          out[n-1]='M';
          *len=n*2;
          return 0;
        }
        // Legacy formats may use a different button or omit the
        // release. Preserve both actual reports in press-first order.
        ghostty_mouse_event_set_action(event,GHOSTTY_MOUSE_ACTION_PRESS);
        r=ghostty_mouse_encoder_encode(encoder,event,(uint8_t *)out,capacity,len);
        ghostty_mouse_event_set_action(event,GHOSTTY_MOUSE_ACTION_RELEASE);
        if(r!=0)return r;
        if(*len<=capacity-n) {
          memcpy(out+*len,release,n);
          *len+=n;
          return 0;
        }
      }
    }
    ghostty_mouse_event_set_action(event,phase==2?GHOSTTY_MOUSE_ACTION_RELEASE:phase==3?GHOSTTY_MOUSE_ACTION_MOTION:GHOSTTY_MOUSE_ACTION_PRESS);
    r=ghostty_mouse_encoder_encode(encoder,event,(uint8_t *)out,capacity,len);
    if(r==0 && phase==0 && *len<=capacity) {
      size_t tail=0;
      ghostty_mouse_event_set_action(event,GHOSTTY_MOUSE_ACTION_RELEASE);
      r=ghostty_mouse_encoder_encode(encoder,event,(uint8_t *)out+*len,capacity-*len,&tail);
      if(r==0) *len+=tail;
    }
  }
  return r;
}
int rp_pointer(RpTerminal *t,int button,int phase,float x,float y,uint32_t cw,uint32_t ch,char *out,size_t capacity,size_t *len) {
  // Taps, presses and motion require only the current reporting mode.
  // Wheels can synthesize arrow keys even when reporting is off.
  bool mouse=false;
  *len=0;
  int r=ghostty_terminal_get(t->terminal,GHOSTTY_TERMINAL_DATA_MOUSE_TRACKING,&mouse);
  if(r!=0 || !mouse)return r;
  return encode_pointer(t,button,phase,x,y,cw,ch,out,capacity,len);
}
int rp_wheel(RpTerminal *t,int down,int col,int row,uint32_t cw,uint32_t ch,char *out,size_t capacity,size_t *len) {
  if(cw==0) cw=1;
  if(ch==0) ch=1;
  return encode_pointer(t,down?GHOSTTY_MOUSE_BUTTON_FIVE:GHOSTTY_MOUSE_BUTTON_FOUR,1,(col+.5f)*cw,(row+.5f)*ch,cw,ch,out,capacity,len);
}
int rp_click(RpTerminal *t,int col,int row,uint32_t cw,uint32_t ch,char *out,size_t capacity,size_t *len) {
  if(cw==0) cw=1;
  if(ch==0) ch=1;
  return rp_pointer(t,GHOSTTY_MOUSE_BUTTON_LEFT,0,(col+.5f)*cw,(row+.5f)*ch,cw,ch,out,capacity,len);
}
static int semantic_row(RpTerminal *t,uint16_t y,GhosttyRowSemanticPrompt *kind,bool *continuation) {
  GhosttyPoint point={.tag=GHOSTTY_POINT_TAG_VIEWPORT,.value.coordinate={.x=0,.y=y}};
  GhosttyGridRef ref={0};GhosttyRow row=0;
  int r=ghostty_terminal_grid_ref(t->terminal,point,&ref);
  if(r==0)r=ghostty_grid_ref_row(&ref,&row);
  if(r==0)r=ghostty_row_get(row,GHOSTTY_ROW_DATA_SEMANTIC_PROMPT,kind);
  if(r==0)r=ghostty_row_get(row,GHOSTTY_ROW_DATA_WRAP_CONTINUATION,continuation);
  return r;
}
// Fold a second group into the seven-bit slot hint: packed glyphs
// need not vary in the low bits. Always verify the entire opaque key.
static inline unsigned glyph_slot(GhosttyCell raw) {
  return (unsigned)(raw^(raw>>7))&127u;
}
// Test the entire candidate suffix before emitting a full plain row.
// Each term is zero only for the exact same opaque cell value. A
// mismatch anywhere leaves the complete suffix for normal decoding.
static bool blank_tail(const GhosttyCell *cells,size_t n,GhosttyCell raw) {
  GhosttyCell delta=0;
  size_t i=0;
  if(n<8) {
    for(;i<n;i++)delta|=cells[i]^raw;
  } else {
    for(;n-i>=8;i+=8) {
      for(size_t j=0;j<8;j++)delta|=cells[i+j]^raw;
      if(delta)return false;
    }
    if(i!=n) {
      for(size_t j=0;j<8;j++)delta|=cells[n-8+j]^raw;
    }
  }
  return !delta;
}
// The consumer requests an incremental update only if its cached viewport
// and local semantic input range still match. Ghostty handles full dirty.
typedef uint8_t (*BeginFrameFn)(void *, const RpFrame *, int32_t, int32_t);
// The returned pointer is only passed to cell callbacks for this row.
typedef void *(*BeginRowFn)(void *, int32_t);
typedef struct {
  GhosttyStyle style;
  GhosttyColorRgb fg,bg;
  uint32_t flags,underline_color;
  uint8_t underline_style;
  uint64_t colors;
} RpPaint;
typedef struct {
  uint32_t flags;
  GhosttyColorRgb fg,bg;
  uint8_t byte,underline;
} RpAscii;
_Static_assert(sizeof(RpAscii)==12,"ASCII suffix layout");
_Static_assert(offsetof(RpAscii,byte)==10,"ASCII spelling offset");
// Pack the six colors, zero text and underline once per paint. Use
// native byte order throughout, exactly as in the RpAscii ABI.
static inline uint64_t color_word(GhosttyColorRgb fg,GhosttyColorRgb bg,uint8_t underline) {
  const uint8_t values[8]={fg.r,fg.g,fg.b,bg.r,bg.g,bg.b,0,underline};
  uint64_t word;
  memcpy(&word,values,sizeof(word));
  return word;
}
static inline void put_ascii(RpAscii *dst,uint32_t flags,uint64_t colors,uint8_t ch) {
  uint8_t bytes[8]={0,0,0,0,0,0,ch,0};
  uint64_t glyph;
  memcpy(&glyph,bytes,sizeof(glyph));
  colors|=glyph;
  dst->flags=flags;
  memcpy((uint8_t *)dst+4,&colors,sizeof(colors));
}
typedef struct {
  uint32_t flags;
  uint16_t y,start,len,link_x,link_len,uri_len;
} RpCompact;
typedef void (*CompactFn)(void *,const RpCompact *,const RpFrame *,const uint8_t *,
                          const RpAscii *,const uint8_t *);

// The public by-value point includes alignment padding and unused
// union bytes. Form its first 16 bytes together on matching ABIs so
// the outgoing argument doesn't reload three partial field stores.
// This is only a coordinate: Ghostty supplies each actual grid ref.
static inline GhosttyPoint viewport_point(uint16_t x,uint16_t y) {
#if (defined(__GNUC__) || defined(__clang__)) && defined(__BYTE_ORDER__) && __BYTE_ORDER__ == __ORDER_LITTLE_ENDIAN__
  if(sizeof(GhosttyPoint)==24 && offsetof(GhosttyPoint,tag)==0 &&
     offsetof(GhosttyPoint,value.coordinate.x)==8 &&
     offsetof(GhosttyPoint,value.coordinate.y)==12) {
    typedef uint32_t Words __attribute__((vector_size(16)));
    Words words={GHOSTTY_POINT_TAG_VIEWPORT,0,x,y};
    GhosttyPoint point={0};
    memcpy(&point,&words,sizeof(words));
    return point;
  }
#endif
  return (GhosttyPoint){.tag=GHOSTTY_POINT_TAG_VIEWPORT,.value.coordinate={.x=x,.y=y}};
}

// Compare only bytes returned by successful live queries. A short
// overlapping final word keeps unaligned destinations in bounds.
static bool same_target(const uint8_t *a,const uint8_t *b,size_t len) {
  if(len<8)return memcmp(a,b,len)==0;
  // Four full words per comparison. The two spans may overlap each
  // other and the last window may overlap the previous full window.
  if(len>=32) {
    size_t i=0;
    for(;;) {
      uint64_t diff=0;
      for(size_t k=0;k<32;k+=8) {
        uint64_t l,r;
        memcpy(&l,a+i+k,8);
        memcpy(&r,b+i+k,8);
        diff|=l^r;
      }
      if(diff)return false;
      if(i==len-32)return true;
      i=i+32<len-32?i+32:len-32;
    }
  }
  for(size_t i=0;i<len-8;i+=8) {
    if(memcmp(a+i,b+i,8))return false;
  }
  return memcmp(a+len-8,b+len-8,8)==0;
}

// Stage a bounded mixed row, including the current style of each styled
// cell and the full bytes of each visible destination. On any unsupported
// column leave the output untouched and let the regular walker handle it.
static int compact_row(RpTerminal *t,const RpFrame *frame,GhosttyCellsView view,
                       uint16_t y,bool overscan,uint32_t row_flags,uint64_t plain_word,const RpPaint *paint,
                       const uint8_t *prefix,size_t start,CompactFn emit,void *row,bool *sent) {
  RpAscii suffix[32];
  // Collect adjacent live URI results in one bounded window. A full
  // window retains its first URI, not a pointer into the grid.
  uint8_t target[512];
  size_t used=0;
  RpCompact info={.y=y,.start=(uint16_t)start};
  size_t n=0;
  bool selected=false;
  const uint32_t plain_flags=row_flags|(1u<<7)|(1u<<8);
  for(size_t col=start;col<view.len;col++) {
    if(n==sizeof(suffix)/sizeof(suffix[0]))return 0;
    GhosttyCell raw=view.ptr[col];
    unsigned slot=glyph_slot(raw);
    const RpGlyph *g=&t->plain[slot];
    if(t->plain_key[slot]==raw && g->valid) {
      // The general walker represents leading empty runs in the prefix.
      if(n==0 && (!g->linked || overscan))return 0;
      if(g->width!=1 || g->codepoint>127)return 0;
      if(!g->codepoint) {
        if(g->linked || !blank_tail(view.ptr+col,view.len-col,raw))return 0;
        put_ascii(&suffix[n],plain_flags,plain_word,0);
        n++;
        break;
      }
      put_ascii(&suffix[n],plain_flags,plain_word,(uint8_t)g->codepoint);
    } else {
      g=&t->styled[slot&63];
      if(t->styled_key[slot&63]!=raw || !g->valid || g->width!=1 || g->codepoint>127 ||
         !paint || paint->underline_style>1 || paint->underline_color)return 0;
      if(!selected) {
        int r=ghostty_render_state_row_get(t->rows,GHOSTTY_RENDER_STATE_ROW_DATA_CELLS,&t->cells);
        if(r!=0)return r;
        selected=true;
      }
      int r=ghostty_render_state_row_cells_select(t->cells,(uint16_t)col);
      if(r!=0)return r;
      GhosttyStyle style={0};
      r=ghostty_render_state_row_cells_get(t->cells,GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_STYLE,&style);
      if(r!=0)return r;
      if(memcmp(&paint->style,&style,sizeof(style)))return 0;
      put_ascii(&suffix[n],row_flags|paint->flags,paint->colors,(uint8_t)g->codepoint);
    }
    if(g->linked && !overscan) {
      GhosttyGridRef ref={0};
      GhosttyPoint point=viewport_point((uint16_t)col,y);
      int r=ghostty_terminal_grid_ref(t->terminal,point,&ref);
      if(r!=0)return r;
      size_t len=0;
      // A single contiguous destination fits inline. Any change of
      // spelling, gap, or larger URI falls back to the ordinary walker.
      if(info.uri_len && info.link_x+info.link_len!=col)return 0;
      r=ghostty_grid_ref_hyperlink_uri(&ref,target+used,sizeof(target)-used,&len);
      if(r==GHOSTTY_OUT_OF_SPACE)return 0;
      if(r!=0)return r;
      if(!len || len>sizeof(target)/2)return 0;
      if(!info.uri_len) {
        info.link_x=(uint16_t)col;
        info.uri_len=(uint16_t)len;
      } else if(len!=info.uri_len)return 0;
      info.link_len++;
      used+=len;
      if(sizeof(target)-used<len) {
        // Equality with a one-URI shift proves equality of each
        // consecutive pair, including any overlapping word tails.
        if(!same_target(target,target+len,used-len))return 0;
        used=len;
      }
    }
    n++;
  }
  if(used>info.uri_len && !same_target(target,target+info.uri_len,used-info.uri_len))return 0;
  info.flags=plain_flags;
  info.len=(uint16_t)n;
  emit(row,&info,frame,prefix,suffix,target);
  *sent=true;
  return 0;
}
typedef struct {
  BeginFrameFn begin;
  BeginRowFn row;
  PlainFn plain;
  CellFn cell;
  CompactFn compact;
} RpFrameCallbacks;

int rp_frame(RpTerminal *t,RpFrame *frame,const RpFrameCallbacks *emit,void *userdata) {
  int r = ghostty_render_state_update(t->render, t->terminal);
  if (r != 0) return r;
  GhosttyColorRgb foreground,background,palette[256];
  bool have_palette=false;
  // GhosttyStyle is a fixed, byte-comparable description. Reuse a
  // resolved codepoint style only within this single render update.
  RpPaint last;
  bool have_style=false;
  GhosttyRenderStateCursor cursor = GHOSTTY_INIT_SIZED(GhosttyRenderStateCursor);
#define GET(key,out) do { r=ghostty_render_state_get(t->render,key,out); if(r!=0)return r; } while(0)
  GET(GHOSTTY_RENDER_STATE_DATA_COLS,&frame->columns);
  GET(GHOSTTY_RENDER_STATE_DATA_ROWS,&frame->rows);
  GET(GHOSTTY_RENDER_STATE_DATA_COLOR_FOREGROUND,&foreground);
  GET(GHOSTTY_RENDER_STATE_DATA_COLOR_BACKGROUND,&background);
  GET(GHOSTTY_RENDER_STATE_DATA_CURSOR,&cursor);
  GhosttyTerminalScrollbar scrollbar = {0};
  r=ghostty_terminal_get(t->terminal,GHOSTTY_TERMINAL_DATA_SCROLLBAR,&scrollbar);
  if(r!=0)return r;
  frame->scroll_total=scrollbar.total;
  frame->scroll_offset=scrollbar.offset;
  frame->scroll_visible=scrollbar.len;
  r=rp_input_flags(t,&frame->input_flags);if(r!=0)return r;
  GhosttyRenderStateOverscan captured={0};
  GET(GHOSTTY_RENDER_STATE_DATA_OVERSCAN,&captured);
  frame->overscan_above=captured.above;frame->overscan_below=captured.below;
  frame->cursor_has_position=cursor.viewport_has_value;
  frame->cursor_x=cursor.viewport_has_value?cursor.viewport_x:0; frame->cursor_y=cursor.viewport_has_value?cursor.viewport_y:0;
  frame->cursor_visible=cursor.visible && cursor.viewport_has_value;
  frame->cursor_style=(uint8_t)cursor.visual_style;frame->cursor_blinking=cursor.blinking;
  // A restored terminal can have command boundaries while its cursor is in output.
  if(!(frame->input_flags&2) && !t->semantic_scanned && !t->semantic_seen) {
    t->semantic_scanned=true;
    GhosttyPoint point={.tag=GHOSTTY_POINT_TAG_VIEWPORT,.value.coordinate={.x=0,.y=cursor.viewport_has_value?cursor.viewport_y:0}};
    GhosttyGridRef ref={0};GhosttySelection output={0};
    if(ghostty_terminal_grid_ref(t->terminal,point,&ref)==0 &&
        ghostty_terminal_select_output(t->terminal,&ref,&output)==0)t->semantic_metadata=true;
    if(t->semantic_metadata)frame->input_flags|=32;
  }
  int input_start=-1,input_end=-1;
  if((frame->input_flags&16) && cursor.viewport_has_value && scrollbar.offset+scrollbar.len>=scrollbar.total) {
    input_start=input_end=cursor.viewport_y;
    for(int y=cursor.viewport_y;y>=0;y--) {
      GhosttyRowSemanticPrompt kind=GHOSTTY_ROW_SEMANTIC_NONE;bool continuation=false;
      r=semantic_row(t,(uint16_t)y,&kind,&continuation);if(r!=0)return r;
      if(kind==GHOSTTY_ROW_SEMANTIC_PROMPT) {input_start=y;break;}
      if(kind!=GHOSTTY_ROW_SEMANTIC_PROMPT_CONTINUATION && !continuation)break;
      input_start=y;
    }
    for(int y=cursor.viewport_y+1;y<frame->rows;y++) {
      GhosttyRowSemanticPrompt kind=GHOSTTY_ROW_SEMANTIC_NONE;bool continuation=false;
      r=semantic_row(t,(uint16_t)y,&kind,&continuation);if(r!=0)return r;
      if(kind!=GHOSTTY_ROW_SEMANTIC_PROMPT_CONTINUATION && !continuation)break;
      input_end=y;
    }
  }
  memcpy(frame->foreground,&foreground,3);
  memcpy(frame->background,&background,3);
  const uint64_t plain_word=color_word(foreground,background,0);
  uint64_t prefix_colors=0;
  memcpy((uint8_t *)&prefix_colors+2,&plain_word,6);
  GET(GHOSTTY_RENDER_STATE_DATA_ROW_ITERATOR,&t->rows);
  bool incremental=emit->begin(userdata,frame,input_start,input_end);
  // Full iteration visits every captured row, starting at the top
  // of the actual overscan. Dirty indices use this same origin.
  int32_t next_y=-(int32_t)captured.above;
  uint16_t index=0;
  uint32_t *graphemes=NULL; size_t capacity=0;
  uint8_t *uri=NULL; size_t uri_capacity=0;
  while (incremental ? ghostty_render_state_row_iterator_next_dirty(t->rows,&index)
                     : ghostty_render_state_row_iterator_next(t->rows)) {
    int32_t viewport_y=incremental ? (int32_t)index-(int32_t)captured.above : next_y++;
    bool overscan=viewport_y<0 || viewport_y>=frame->rows;
    if(viewport_y<-RP_OVERSCAN || viewport_y>=frame->rows+RP_OVERSCAN) continue;
    uint16_t y=overscan ? 0 : (uint16_t)viewport_y;
    GhosttyRow raw_row=0; bool wrapped=false,continuation=false;
    r=ghostty_render_state_row_get(t->rows,GHOSTTY_RENDER_STATE_ROW_DATA_RAW,&raw_row);if(r!=0)break;
    r=ghostty_row_get(raw_row,GHOSTTY_ROW_DATA_WRAP,&wrapped);if(r!=0)break;
    r=ghostty_row_get(raw_row,GHOSTTY_ROW_DATA_WRAP_CONTINUATION,&continuation);if(r!=0)break;
    // Client-local row metadata occupies bits above the color-role fields.
    uint32_t row_flags=((!overscan && input_start>=0 && y>=input_start && y<=input_end)?(1u<<30):0)|(1u<<29)|((uint32_t)wrapped<<27)|((uint32_t)continuation<<28);
    void *row=emit->row(userdata,viewport_y);
    if(!row)continue;
    bool have_cells=false;
    GhosttyCellsView view={0};
    r=ghostty_render_state_row_get(t->rows,GHOSTTY_RENDER_STATE_ROW_DATA_CELLS_RAW,&view);if(r!=0)break;
    // Batch adjacent runs, flushing before a complex cell to preserve x order.
    // Emit the leading printable, one-column ASCII as bytes. The
    // ordinary run path handles longer lines, blanks, and all suffixes.
    uint8_t prefix[256];
    RpGlyphRun runs[64];
    size_t prefix_len=0,pending=0;
    const uint32_t plain_flags=row_flags|(1u<<7)|(1u<<8);
    // Test the full key once. A verified nonprintable hit may be
    // a uniform blank tail; a miss cannot prove that tail. At the
    // prefix limit the ordinary walker handles any remaining columns.
    size_t limit=view.len<sizeof(prefix) ? view.len : sizeof(prefix);
    bool padded=false;
    while(prefix_len<limit) {
      GhosttyCell raw=view.ptr[prefix_len];
      unsigned slot=glyph_slot(raw);
      int8_t token=t->plain[slot].ascii;
      if(t->plain_key[slot]!=raw)break;
      if(token<=0) {
        padded=token<0 && blank_tail(view.ptr+prefix_len,view.len-prefix_len,raw);
        break;
      }
      prefix[prefix_len++]=(uint8_t)token;
    }
    if(padded || prefix_len==view.len) {
      if(view.len)emit->plain(row,prefix,prefix_word(prefix_colors,(uint16_t)view.len),
          (RpBatch){plain_flags,y,(uint16_t)prefix_len},runs,0);
      continue;
    }
    if(view.len==frame->columns && have_style) {
      bool sent=false;
      r=compact_row(t,frame,view,y,overscan,row_flags,plain_word,&last,prefix,prefix_len,emit->compact,row,&sent);
      if(r!=0)break;
      if(sent)continue;
    }
    for(size_t column=prefix_len;column<view.len;column++) {
      uint16_t x=(uint16_t)column;
      GhosttyCell raw=view.ptr[column];
      unsigned hash=glyph_slot(raw);
      RpGlyph *plain=&t->plain[hash];
      RpGlyph *styled=NULL;
      GhosttyCellContentTag content_tag=GHOSTTY_CELL_CONTENT_CODEPOINT;
      bool has_link=false;
      uint8_t width;
      const bool miss=!plain->valid || t->plain_key[hash]!=raw;
      RpGlyph *alternate=&t->styled[hash & 63];
      if(miss && alternate->valid && t->styled_key[hash&63]==raw) {
        styled=alternate;
        has_link=styled->linked;
        width=styled->width;
        plain=NULL;
      } else if(miss) {
        GhosttyCellWide wide;
        bool has_style;
        r=ghostty_cell_get(raw,GHOSTTY_CELL_DATA_WIDE,&wide);if(r!=0)goto done;
        r=ghostty_cell_get(raw,GHOSTTY_CELL_DATA_CONTENT_TAG,&content_tag);if(r!=0)goto done;
        r=ghostty_cell_get(raw,GHOSTTY_CELL_DATA_HAS_HYPERLINK,&has_link);if(r!=0)goto done;
        r=ghostty_cell_get(raw,GHOSTTY_CELL_DATA_HAS_STYLING,&has_style);if(r!=0)goto done;
        width=wide==GHOSTTY_CELL_WIDE_WIDE ? 2 :
            (wide==GHOSTTY_CELL_WIDE_SPACER_TAIL || wide==GHOSTTY_CELL_WIDE_SPACER_HEAD ? 0 : 1);
        if(content_tag==GHOSTTY_CELL_CONTENT_CODEPOINT) {
          uint32_t cp;
          r=ghostty_cell_get(raw,GHOSTTY_CELL_DATA_CODEPOINT,&cp);if(r!=0)goto done;
          RpGlyph *glyph=plain;
          if(has_style) {
            // Keep styled codepoints from displacing common plain glyphs.
            glyph=styled=alternate;
            t->styled_key[hash&63]=raw;
            plain=NULL;
          } else {
            t->plain_key[hash]=raw;
          }
          *glyph=(RpGlyph){.codepoint=cp,.width=width,.valid=true,.linked=has_link,
             .ascii=(!has_link && width==1 && cp<128) ? (cp ? (int8_t)cp : -1) : 0};
        } else {
          plain=NULL;
        }
      }
      // History rows carry no OSC 8 destinations. There, even a
      // linked plain glyph needs only its actual codepoint and width.
      if(plain && (!plain->linked || overscan)) {
        // Never coalesce visible links, styling or grapheme side data.
        if(column==prefix_len && column<sizeof(prefix) && plain->ascii>0) {
          prefix[prefix_len++]=(uint8_t)plain->ascii;
        } else {
          size_t start=column;
          // Consume a whole cache line of identical raw blanks at a
          // time. Leave any mixed group to the exact scalar walk.
          if(plain->codepoint==0) {
            while(view.len-column>8) {
              GhosttyCell different=0;
              for(size_t i=1;i<=8;i++)different|=view.ptr[column+i]^raw;
              if(different)break;
              column+=8;
            }
          }
          while(column+1<view.len && view.ptr[column+1]==raw) column++;
          runs[pending++]=(RpGlyphRun){plain->codepoint,(uint16_t)(column-start+1),plain->width};
        }
        if(pending<sizeof(runs)/sizeof(runs[0]) && column+1<view.len)continue;
      }
      if(pending || prefix_len) {
        emit->plain(row,prefix,prefix_word(prefix_colors,(uint16_t)prefix_len),
                       (RpBatch){plain_flags,y,(uint16_t)prefix_len},runs,pending);
        pending=0;
        prefix_len=0;
      }
      if(plain) {
        if(!plain->linked || overscan)continue;
        has_link=true;
        width=plain->width;
      }
      size_t uri_len=0;
      if(has_link && width>0 && !overscan) {
        GhosttyGridRef ref={0};
        GhosttyPoint point=viewport_point(x,y);
        r=ghostty_terminal_grid_ref(t->terminal,point,&ref);if(r!=0)goto done;
        r=ghostty_grid_ref_hyperlink_uri(&ref,uri,uri_capacity,&uri_len);
        if(r==GHOSTTY_OUT_OF_SPACE && uri_len<=65536) {
          uint8_t *next=realloc(uri,uri_len);
          if(!next) {r=GHOSTTY_OUT_OF_MEMORY;goto done;}
          uri=next;uri_capacity=uri_len;
          r=ghostty_grid_ref_hyperlink_uri(&ref,uri,uri_capacity,&uri_len);
        }
        if(uri_len>65536) {uri_len=0;r=0;}
        if(r!=0)goto done;
      }
      if(plain) {
        // A hyperlink does not by itself require a style or grapheme
        // lookup. Use the fresh URI and the current row's default colors.
        RpCell cell={plain_flags,0,x,y,foreground,background,width,0};
        emit->cell(row,&cell,&plain->codepoint,plain->codepoint!=0,uri,uri_len);
        continue;
      }
      if(!have_cells) {
        r=ghostty_render_state_row_get(t->rows,GHOSTTY_RENDER_STATE_ROW_DATA_CELLS,&t->cells);
        if(r!=0)goto done;
        have_cells=true;
      }
      r=ghostty_render_state_row_cells_select(t->cells,x);if(r!=0)goto done;
      uint32_t count=0;
      GhosttyStyle style={0};
      GhosttyColorRgb fg=foreground,bg=background;
#define CELL(key,out) do { r=ghostty_render_state_row_cells_get(t->cells,key,out); if(r!=0)goto done; } while(0)
      if(styled)count=styled->codepoint!=0;
      else CELL(GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_LEN,&count);
      CELL(GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_STYLE,&style);
      // Check the actual style at this position, never a page-local ID.
      // Background-only cells and clusters always take the general path.
      if(styled && have_style && !memcmp(&last.style,&style,sizeof(style))) {
        RpCell cell={row_flags|last.flags,last.underline_color,x,y,last.fg,last.bg,width,last.underline_style};
        emit->cell(row,&cell,&styled->codepoint,count,uri,uri_len);
        continue;
      }
      // No explicit color is reported as INVALID_VALUE; retain resolved defaults.
      int fg_default = ghostty_render_state_row_cells_get(t->cells,GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_FG_COLOR,&fg) != 0;
      int bg_default = ghostty_render_state_row_cells_get(t->cells,GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_BG_COLOR,&bg) != 0;
      if(count>4096) { r=GHOSTTY_LIMIT_EXCEEDED; goto done; }
      if(!styled && count>capacity) {
        uint32_t *next=realloc(graphemes,count*sizeof(*graphemes));
        if(!next) { r=GHOSTTY_OUT_OF_MEMORY; goto done; }
        graphemes=next; capacity=count;
      }
      if(!styled && count) {
        GhosttyCodepointBuffer buffer={.ptr=graphemes,.cap=capacity};
        CELL(GHOSTTY_RENDER_STATE_ROW_CELLS_DATA_GRAPHEMES_BUF,&buffer);
      }
      uint32_t flags=row_flags | ((style.flags & GHOSTTY_STYLE_FLAG_BOLD) != 0) | (((style.flags & GHOSTTY_STYLE_FLAG_ITALIC) != 0)<<1) | (((style.flags & GHOSTTY_STYLE_FLAG_FAINT) != 0)<<2) |
          (((style.flags & GHOSTTY_STYLE_FLAG_INVERSE) != 0)<<3) | (((style.flags & GHOSTTY_STYLE_FLAG_INVISIBLE) != 0)<<4) | (((style.flags & GHOSTTY_STYLE_FLAG_STRIKETHROUGH) != 0)<<5) |
          ((GHOSTTY_STYLE_UNDERLINE(style)!=0)<<6) | (fg_default<<7) | (bg_default<<8);
      if (style.fg_color.tag == GHOSTTY_STYLE_COLOR_PALETTE)
        flags |= (1u<<9) | ((uint32_t)style.fg_color.value.palette<<11);
      if (content_tag == GHOSTTY_CELL_CONTENT_BG_COLOR_PALETTE) {
        GhosttyColorPaletteIndex index=0;
        ghostty_cell_get(raw,GHOSTTY_CELL_DATA_COLOR_PALETTE,&index);
        flags |= (1u<<10) | ((uint32_t)index<<19);
      } else if (style.bg_color.tag == GHOSTTY_STYLE_COLOR_PALETTE) {
        flags |= (1u<<10) | ((uint32_t)style.bg_color.value.palette<<19);
      }
      uint8_t underline_style=(uint8_t)GHOSTTY_STYLE_UNDERLINE(style);
      uint32_t underline_color=0;
      if(underline_style!=0) {
        if(style.underline_color.tag==GHOSTTY_STYLE_COLOR_RGB) {
          GhosttyColorRgb uc=style.underline_color.value.rgb;
          underline_color=0xff000000u|((uint32_t)uc.r<<16)|((uint32_t)uc.g<<8)|(uint32_t)uc.b;
        } else if(style.underline_color.tag==GHOSTTY_STYLE_COLOR_PALETTE) {
          // Resolved cell colors don't need the full palette. Fetch
          // this update's table once, only for indexed underlines.
          if(!have_palette) {
            r=ghostty_render_state_get(t->render,GHOSTTY_RENDER_STATE_DATA_COLOR_PALETTE,&palette);
            if(r!=0)goto done;
            have_palette=true;
          }
          GhosttyColorRgb uc=palette[style.underline_color.value.palette];
          underline_color=0xff000000u|((uint32_t)uc.r<<16)|((uint32_t)uc.g<<8)|(uint32_t)uc.b;
        }
      }
      if(styled) {
        last.style=style;last.fg=fg;last.bg=bg;
        last.flags=flags & ~row_flags;
        last.underline_style=underline_style;last.underline_color=underline_color;
        last.colors=color_word(fg,bg,underline_style);
        have_style=true;
      }
      RpCell cell={flags,underline_color,x,y,fg,bg,width,underline_style};
      emit->cell(row,&cell,styled ? &styled->codepoint : graphemes,count,uri,uri_len);
    }
  }
done:
  free(graphemes);free(uri);
  if(r==0)r=ghostty_render_state_clean(t->render);
  return r;
}

// Borrowed pixels and placement geometry: copied or reused by Rust before returning.
typedef struct {
  uint64_t generation;
  uint32_t id,width,height,format,layer;
  int32_t z,col,row;
  uint32_t ox,oy,dw,dh,sx,sy,sw,sh;
} RpImage;
typedef void (*ImageFn)(void*,const RpImage*,const uint8_t*,size_t);
typedef struct {
  uint64_t placements, storage;
  uint32_t cw, ch;
  uint16_t cols, rows;
} RpImageState;
int rp_storage_generation(RpTerminal *t,uint64_t *generation) {
  *generation=0;
  GhosttyKittyGraphics storage=NULL;
  int r=ghostty_terminal_get(t->terminal,GHOSTTY_TERMINAL_DATA_KITTY_GRAPHICS,&storage);
  if(r==GHOSTTY_NO_VALUE || !storage)return 0;
  if(r!=0)return r;
  return ghostty_kitty_graphics_get(storage,GHOSTTY_KITTY_GRAPHICS_DATA_GENERATION,generation);
}
int rp_image_state(RpTerminal *t,RpImageState *state) {
  uint32_t pw=0,ph=0;
  int r=ghostty_terminal_get(t->terminal,GHOSTTY_TERMINAL_DATA_WIDTH_PX,&pw);
  if(r==0)r=ghostty_terminal_get(t->terminal,GHOSTTY_TERMINAL_DATA_HEIGHT_PX,&ph);
  // The caller supplies the grid dimensions from this render update.
  if(r==0 && state->storage)r=ghostty_render_state_get(t->render,GHOSTTY_RENDER_STATE_DATA_IMAGE_PLACEMENTS_GENERATION,&state->placements);
  if(r!=0)return r;
  state->cw=state->cols?pw/state->cols:8;
  state->ch=state->rows?ph/state->rows:16;
  return 0;
}
int rp_images(RpTerminal *t,const RpImageState *state,ImageFn callback,void *userdata) {
  GhosttyKittyGraphics storage=NULL;
  int r=ghostty_terminal_get(t->terminal,GHOSTTY_TERMINAL_DATA_KITTY_GRAPHICS,&storage);
  if(r==GHOSTTY_NO_VALUE || !storage)return 0;
  if(r!=0)return r;
  if(!t->images)r=ghostty_render_state_image_iterator_new(NULL,&t->images);
  if(r==0)r=ghostty_render_state_get(t->render,GHOSTTY_RENDER_STATE_DATA_IMAGE_ITERATOR,&t->images);
  GhosttyRenderStateImageIterator images=t->images;
  size_t count=0;
  while(r==0 && count++<4096 && ghostty_render_state_image_iterator_next(images)) {
    RpImage image={0};GhosttyImageProtocol protocol=0;
    GhosttyRenderStateImageData keys[]={GHOSTTY_RENDER_STATE_IMAGE_DATA_PROTOCOL,GHOSTTY_RENDER_STATE_IMAGE_DATA_IMAGE_ID,
      GHOSTTY_RENDER_STATE_IMAGE_DATA_IMAGE_GENERATION,GHOSTTY_RENDER_STATE_IMAGE_DATA_LAYER,GHOSTTY_RENDER_STATE_IMAGE_DATA_Z,
      GHOSTTY_RENDER_STATE_IMAGE_DATA_VIEWPORT_COL,GHOSTTY_RENDER_STATE_IMAGE_DATA_VIEWPORT_ROW,
      GHOSTTY_RENDER_STATE_IMAGE_DATA_CELL_OFFSET_X,GHOSTTY_RENDER_STATE_IMAGE_DATA_CELL_OFFSET_Y,
      GHOSTTY_RENDER_STATE_IMAGE_DATA_PIXEL_WIDTH,GHOSTTY_RENDER_STATE_IMAGE_DATA_PIXEL_HEIGHT,
      GHOSTTY_RENDER_STATE_IMAGE_DATA_SOURCE_X,GHOSTTY_RENDER_STATE_IMAGE_DATA_SOURCE_Y,
      GHOSTTY_RENDER_STATE_IMAGE_DATA_SOURCE_WIDTH,GHOSTTY_RENDER_STATE_IMAGE_DATA_SOURCE_HEIGHT};
    void *values[]={&protocol,&image.id,&image.generation,&image.layer,&image.z,&image.col,&image.row,
      &image.ox,&image.oy,&image.dw,&image.dh,&image.sx,&image.sy,&image.sw,&image.sh};
    r=ghostty_render_state_image_get_multi(images,15,keys,values,NULL);
    if(r!=0)break;
    if(protocol!=GHOSTTY_IMAGE_PROTOCOL_KITTY)continue;
    // The iterator includes overscan. Do not fetch or copy pixels for
    // placements entirely outside the viewport, even when scrolling.
    int64_t cell_height=state->ch ? state->ch : 1;
    int64_t cells=((int64_t)image.oy+image.dh+cell_height-1)/cell_height;
    if((int64_t)image.row+cells<=0 || image.row>=state->rows)continue;
    GhosttyKittyGraphicsImage pixels=ghostty_kitty_graphics_image(storage,image.id);
    if(!pixels)continue;
    GhosttyString pixels_data={0};
    GhosttyKittyGraphicsImageData pkeys[]={GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_WIDTH,GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_HEIGHT,
      GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_FORMAT,GHOSTTY_KITTY_GRAPHICS_IMAGE_DATA_PIXELS};
    void *pvalues[]={&image.width,&image.height,&image.format,&pixels_data};
    int result=ghostty_kitty_graphics_image_get_multi(pixels,4,pkeys,pvalues,NULL);
    if(result==GHOSTTY_NO_VALUE)continue;
    if(result!=0){r=result;break;}
    if(pixels_data.ptr && pixels_data.len && image.width && image.height && image.dw && image.dh)callback(userdata,&image,(const uint8_t *)pixels_data.ptr,pixels_data.len);
  }
  return r;
}
int rp_animation_tick(RpTerminal *t,uint64_t now,uint64_t *next,uint8_t *playing,uint64_t *generation) {
  *playing=0;GhosttyKittyGraphics storage=NULL;
  int r=ghostty_terminal_get(t->terminal,GHOSTTY_TERMINAL_DATA_KITTY_GRAPHICS,&storage);
  if(r==GHOSTTY_NO_VALUE || !storage)return 0;
  if(r!=0)return r;
  r=ghostty_kitty_graphics_animation_tick(storage,now,next);
  if(r==0)*playing=1;
  else if(r!=GHOSTTY_NO_VALUE)return r;
  // A tick may have changed pixels. Only the storage handle, not
  // individual images, remains valid across the tick.
  return ghostty_kitty_graphics_get(storage,GHOSTTY_KITTY_GRAPHICS_DATA_GENERATION,generation);
}

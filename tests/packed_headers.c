// Packed-header VA lifetime/framing regression. No external files or encoder library provide headers:
// obtain the native parameter sets once, then feed them through VA packed sequence mode.
// usage: packed_headers DEVICE h264|hevc|hevc444|hevc44410 OUTPUT [MASK]
#include <va/va.h>
#include <va/va_drm.h>
#include <va/va_enc_h264.h>
#include <va/va_enc_hevc.h>
#include <libavcodec/avcodec.h>
#include <libavutil/error.h>
#include <libavutil/pixdesc.h>
#include <libavutil/intreadwrite.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#define W 640
#define H 360
#define CHECK(x) do { VAStatus s_=(x); if(s_){fprintf(stderr,"%s: %s\n",#x,vaErrorStr(s_));exit(1);} } while(0)
#define REQUIRE(x) do { if(!(x)){fprintf(stderr,"%s:%d: %s\n",__FILE__,__LINE__,#x);exit(1);} } while(0)
static VADisplay d;
static int hevc, chroma444, depth=8;
static unsigned requested;
static int period=120;
struct encoder { VAConfigID config; VAContextID context; VASurfaceID surface; VABufferID coded; };
static VABufferID buffer(struct encoder *e, int type, const void *data, size_t size) {
    VABufferID id; CHECK(vaCreateBuffer(d,e->context,type,size,1,(void *)data,&id)); return id;
}
static void render(struct encoder *e, int type, const void *data, size_t size) {
    VABufferID id=buffer(e,type,data,size); CHECK(vaRenderPicture(d,e->context,&id,1)); CHECK(vaDestroyBuffer(d,id));
}
static void create(struct encoder *e, unsigned mask) {
    VAProfile profile=hevc?(chroma444?(depth==10?VAProfileHEVCMain444_10:VAProfileHEVCMain444):VAProfileHEVCMain):VAProfileH264High;
    unsigned rt=chroma444?(depth==10?VA_RT_FORMAT_YUV444_10:VA_RT_FORMAT_YUV444):VA_RT_FORMAT_YUV420;
    VAConfigAttrib cap={VAConfigAttribEncPackedHeaders,0}; CHECK(vaGetConfigAttributes(d,profile,VAEntrypointEncSlice,&cap,1));
    REQUIRE(!(cap.value & VA_ENC_PACKED_HEADER_SLICE)); REQUIRE((cap.value & mask)==mask);
    if(hevc){VAConfigAttrib feature={VAConfigAttribEncHEVCFeatures,0};CHECK(vaGetConfigAttributes(d,profile,VAEntrypointEncSlice,&feature,1));VAConfigAttribValEncHEVCFeatures actual={.value=feature.value};REQUIRE(actual.bits.temporal_mvp==0);}
    VAConfigAttrib attrs[]={{VAConfigAttribRTFormat,rt},{VAConfigAttribRateControl,VA_RC_CQP},{VAConfigAttribEncPackedHeaders,mask}};
    CHECK(vaCreateConfig(d,profile,VAEntrypointEncSlice,attrs,3,&e->config));
    VAConfigAttrib *queried=calloc(vaMaxNumConfigAttributes(d),sizeof *queried); int n; VAProfile p; VAEntrypoint ep;
    CHECK(vaQueryConfigAttributes(d,e->config,&p,&ep,queried,&n)); int found=0;
    for(int i=0;i<n;i++)if(queried[i].type==VAConfigAttribEncPackedHeaders){REQUIRE(queried[i].value==mask);found=1;}
    REQUIRE(found); free(queried);
    VASurfaceAttrib pixel={.type=VASurfaceAttribPixelFormat,.flags=VA_SURFACE_ATTRIB_SETTABLE,.value={.type=VAGenericValueTypeInteger,.value.i=chroma444?(depth==10?VA_FOURCC_Q416:VA_FOURCC_444P):VA_FOURCC_NV12}};
    CHECK(vaCreateSurfaces(d,rt,W,H,&e->surface,1,&pixel,1));
    CHECK(vaCreateContext(d,e->config,W,H,VA_PROGRESSIVE,&e->surface,1,&e->context));
    e->coded=buffer(e,VAEncCodedBufferType,NULL,W*H*4);
}
static void destroy(struct encoder *e) {
    CHECK(vaDestroyBuffer(d,e->coded)); CHECK(vaDestroyContext(d,e->context));
    CHECK(vaDestroySurfaces(d,&e->surface,1)); CHECK(vaDestroyConfig(d,e->config));
}
static int test_sample(int frame,int plane,int x,int y) {
    static const int base[2][3]={{40,70,180},{180,160,90}};
    int horizontal=x<W/2?-1:1,vertical=y<H/2?-1:1;
    int value=base[frame?1:0][plane];
    value+=plane==0?12*horizontal+6*vertical:plane==1?13*horizontal-7*vertical:-9*horizontal+15*vertical;
    return (value<<(depth-8))+(depth==10?((x+2*y+frame+plane)&3):0);
}
static void begin(struct encoder *e,int frame) {
    VAImage image; CHECK(vaDeriveImage(d,e->surface,&image)); unsigned char *map;
    CHECK(vaMapBuffer(d,image.buf,(void **)&map));
    if(image.num_planes==1){
        // The unsupported CPU RGB input used by load_failure_recovery is not NV12.
        REQUIRE(image.pitches[0]>=W*4&&image.data_size>=(size_t)image.pitches[0]*H);
        memset(map,0,image.data_size);
    }else if(chroma444){
        REQUIRE(image.num_planes==3&&image.format.fourcc==(depth==10?VA_FOURCC_Q416:VA_FOURCC_444P));
        for(int p=0;p<3;p++)for(int y=0;y<H;y++)for(int x=0;x<W;x++){
            unsigned char *pixel=map+image.offsets[p]+(size_t)y*image.pitches[p]+x*(depth==10?2:1);
            int value=test_sample(frame,p,x,y);
            if(depth==10)AV_WL16(pixel,value<<6);else *pixel=value;
        }
    }else{
        for(unsigned p=0;p<2;p++)for(int y=0;y<(p?H/2:H);y++) {
            unsigned char *line=map+image.offsets[p]+(size_t)y*image.pitches[p];
            for(int x=0;x<W;x++)line[x]=p?(x%2?(frame?90:180):(frame?160:70)):(frame?180:40);
        }
    }
    CHECK(vaUnmapBuffer(d,image.buf)); CHECK(vaDestroyImage(d,image.image_id)); CHECK(vaBeginPicture(d,e->context,e->surface));
    if(hevc) {
        VAEncSequenceParameterBufferHEVC s={0}; s.general_profile_idc=chroma444?4:1;s.general_level_idc=120;
        s.pic_width_in_luma_samples=((W+31)/32)*32;s.pic_height_in_luma_samples=((H+31)/32)*32;
        s.intra_period=period;s.intra_idr_period=period;s.ip_period=1;
        s.seq_fields.bits.chroma_format_idc=chroma444?3:1;s.seq_fields.bits.bit_depth_luma_minus8=depth-8;s.seq_fields.bits.bit_depth_chroma_minus8=depth-8;
        s.log2_min_luma_coding_block_size_minus3=1;s.log2_diff_max_min_luma_coding_block_size=1;
        s.log2_min_transform_block_size_minus2=0;s.log2_diff_max_min_transform_block_size=3;s.max_transform_hierarchy_depth_inter=3;s.max_transform_hierarchy_depth_intra=3;
        VAEncPictureParameterBufferHEVC p={0};p.coded_buf=e->coded;p.pic_init_qp=29;p.decoded_curr_pic.pic_order_cnt=frame*2;
        p.pic_fields.bits.idr_pic_flag=!frame;p.pic_fields.bits.coding_type=frame?2:1;p.pic_fields.bits.reference_pic_flag=1;
        VAEncSliceParameterBufferHEVC sl={0};sl.num_ctu_in_slice=((W+31)/32)*((H+31)/32);sl.slice_type=frame?1:2;
        render(e,VAEncSequenceParameterBufferType,&s,sizeof s);render(e,VAEncPictureParameterBufferType,&p,sizeof p);render(e,VAEncSliceParameterBufferType,&sl,sizeof sl);
    } else {
        VAEncSequenceParameterBufferH264 s={0};s.level_idc=40;s.intra_period=period;s.intra_idr_period=period;s.ip_period=1;s.max_num_ref_frames=1;
        s.picture_width_in_mbs=(W+15)/16;s.picture_height_in_mbs=(H+15)/16;s.seq_fields.bits.chroma_format_idc=1;s.seq_fields.bits.frame_mbs_only_flag=1;
        s.frame_cropping_flag=1;s.frame_crop_bottom_offset=(((H+15)/16)*16-H)/2;
        s.seq_fields.bits.direct_8x8_inference_flag=1;
        VAEncPictureParameterBufferH264 p={0};p.coded_buf=e->coded;p.pic_init_qp=29;p.frame_num=frame;p.CurrPic.TopFieldOrderCnt=frame*2;
        p.pic_fields.bits.idr_pic_flag=!frame;p.pic_fields.bits.reference_pic_flag=1;p.pic_fields.bits.entropy_coding_mode_flag=1;p.pic_fields.bits.transform_8x8_mode_flag=1;
        VAEncSliceParameterBufferH264 sl={0};sl.num_macroblocks=((W+15)/16)*((H+15)/16);sl.slice_type=frame?0:2;
        render(e,VAEncSequenceParameterBufferType,&s,sizeof s);render(e,VAEncPictureParameterBufferType,&p,sizeof p);render(e,VAEncSliceParameterBufferType,&sl,sizeof sl);
    }
}
static int prefix(const unsigned char *b,size_t n,size_t at);
static unsigned char *end(struct encoder *e,size_t *size) {
    CHECK(vaEndPicture(d,e->context));CHECK(vaSyncSurface(d,e->surface));VACodedBufferSegment *segment;
    CHECK(vaMapBuffer(d,e->coded,(void **)&segment));*size=0;
    for(VACodedBufferSegment*s=segment;s;s=s->next) {
        unsigned nals=0;const unsigned char *data=s->buf;
        for(size_t i=0;i<s->size;i++){int p=prefix(data,s->size,i);if(p){nals++;i+=(size_t)p-1;}}
        if(nals>1)REQUIRE(!(s->status&VA_CODED_BUF_STATUS_SINGLE_NALU));
        *size+=s->size;
    }
    unsigned char *bytes=calloc(1,*size+AV_INPUT_BUFFER_PADDING_SIZE);size_t at=0;
    for(VACodedBufferSegment*s=segment;s;s=s->next){memcpy(bytes+at,s->buf,s->size);at+=s->size;}
    CHECK(vaUnmapBuffer(d,e->coded));return bytes;
}
static int prefix(const unsigned char *b,size_t n,size_t at) {
    if(at+4<=n&&!memcmp(b+at,"\0\0\0\1",4))return 4;
    if(at+3<=n&&!memcmp(b+at,"\0\0\1",3))return 3;
    return 0;
}
static size_t parameters(const unsigned char *b,size_t n,unsigned char *out) {
    size_t used=0;
    for(size_t at=0;at<n;){int p=prefix(b,n,at);REQUIRE(p);size_t start=at+p,end=start;
        while(end<n&&!prefix(b,n,end))end++;
        int type=hevc?((b[start]>>1)&63):(b[start]&31);
        int sequence=hevc?(type==32||type==33):type==7, picture=hevc?type==34:type==8;
        if((sequence&&(requested&VA_ENC_PACKED_HEADER_SEQUENCE))||(picture&&(requested&VA_ENC_PACKED_HEADER_PICTURE))){memcpy(out+used,b+at,end-at);used+=end-at;}at=end;
    }return used;
}
static void packed(struct encoder *e,unsigned type,const void *bytes,size_t size,int escaped) {
    VAEncPackedHeaderParameterBuffer p={.type=type,.bit_length=size*8,.has_emulation_bytes=escaped};
    // Separate RenderPicture calls, and destroy both VA buffers before EndPicture.
    render(e,VAEncPackedHeaderParameterBufferType,&p,sizeof p);render(e,VAEncPackedHeaderDataBufferType,bytes,size);
}
static const unsigned char uuid[16]={0,0,1,0x63,0,0,0,1,0x68,0x69,0x6a,0x6b,0x6c,0x6d,0x6e,0x6f};
static void sei(struct encoder *e,int suffix,int frame,unsigned type) {
    unsigned char bytes[64]={0,0,0,1};size_t n=4;
    bytes[n++]=hevc?(suffix?80:78):6;if(hevc)bytes[n++]=1;
    bytes[n++]=5;bytes[n++]=17;memcpy(bytes+n,uuid,sizeof uuid);n+=sizeof uuid;
    bytes[n++]=0x31+frame;bytes[n++]=0x80;packed(e,type,bytes,n,0);
}
static void check_au(const unsigned char *b,size_t n,int frame) {
    int vcl=0,suffix=0,metadata=0,aud=0;
    for(size_t at=0;at<n;){int p=prefix(b,n,at);REQUIRE(p);size_t start=at+p,end=start;
        while(end<n&&!prefix(b,n,end))end++;
        REQUIRE(end>start);int type=hevc?((b[start]>>1)&63):(b[start]&31);
        if(hevc?type<=31:(type==1||type==5)){REQUIRE(!suffix);vcl++;}
        if(hevc?type==35:type==9)aud++;
        if((hevc&&(type==39||type==40))||(!hevc&&type==6)) {
            unsigned char rbsp[128];size_t length=0;int zeros=0;
            for(size_t i=start+(hevc?2:1);i<end;i++){unsigned char value=b[i];if(zeros>=2&&value==3){zeros=0;continue;}REQUIRE(length<sizeof rbsp);rbsp[length++]=value;zeros=value==0?zeros+1:0;}
            for(size_t off=0;off+20<=length;off++){if(rbsp[off]==5&&rbsp[off+1]==17&&!memcmp(rbsp+off+2,uuid,16)){REQUIRE(rbsp[off+18]==0x31+frame);metadata++;break;}}
            if(hevc&&type==40){REQUIRE(vcl);suffix++;}
        }at=end;
    }
    REQUIRE(vcl>0);REQUIRE(metadata==(hevc?2:1));if(hevc){REQUIRE(suffix==1);REQUIRE(aud==(frame==0));}
}
static void decoded_picture(AVFrame *frame,int index) {
    REQUIRE(index<2&&frame->width==W&&frame->height==H);
    const AVPixFmtDescriptor *format=av_pix_fmt_desc_get(frame->format);REQUIRE(format);
    REQUIRE(format->nb_components==3&&!(format->flags&AV_PIX_FMT_FLAG_RGB));
    REQUIRE(format->comp[0].depth==depth&&format->comp[1].depth==depth&&format->comp[2].depth==depth);
    REQUIRE(format->log2_chroma_w==(chroma444?0:1)&&format->log2_chroma_h==(chroma444?0:1));
    if(chroma444){
        REQUIRE(format->flags&AV_PIX_FMT_FLAG_PLANAR);
        REQUIRE(frame->pict_type==(index?AV_PICTURE_TYPE_P:AV_PICTURE_TYPE_I));
        for(int p=0;p<3;p++)for(int quadrant=0;quadrant<4;quadrant++){
            long long observed=0,wanted=0,absolute_error=0,count=0;
            int x0=(quadrant&1)*W/2,y0=(quadrant>>1)*H/2;
            for(int y=y0;y<y0+H/2;y++)for(int x=x0;x<x0+W/2;x++){
                const unsigned char *pixel=frame->data[p]+(size_t)y*frame->linesize[p]+x*(depth==10?2:1);
                int got=depth==10?AV_RL16(pixel):*pixel,want=test_sample(index,p,x,y);
                observed+=got;wanted+=want;absolute_error+=abs(got-want);count++;
            }
            int scale=1<<(depth-8);
            if(llabs(observed-wanted)>count*4*scale||absolute_error>count*6*scale){fprintf(stderr,"decoded 444 depth %d frame %d plane %d quadrant %d mean %.2f expected %.2f MAE %.2f\n",depth,index,p,quadrant,(double)observed/count,(double)wanted/count,(double)absolute_error/count);exit(1);}
        }
        return;
    }
    double sum=0;for(int y=0;y<H;y++)for(int x=0;x<W;x++)sum+=frame->data[0][(size_t)y*frame->linesize[0]+x];
    double mean=sum/(W*H);REQUIRE(mean>(index?170:30)&&mean<(index?190:50));
}
static void parse_and_decode(unsigned char *stream,size_t size) {
    enum AVCodecID id=hevc?AV_CODEC_ID_HEVC:AV_CODEC_ID_H264;
    AVCodecParserContext *parser=av_parser_init(id);REQUIRE(parser);AVCodecContext *codec=avcodec_alloc_context3(avcodec_find_decoder(id));
    codec->err_recognition=AV_EF_EXPLODE;REQUIRE(avcodec_open2(codec,codec->codec,NULL)>=0);
    AVFrame *frame=av_frame_alloc();AVPacket *packet=av_packet_alloc();int aus=0,decoded=0;size_t at=0;
    for(;;){int flushing=at==size;unsigned char *out=NULL;int bytes=0;int used=av_parser_parse2(parser,codec,&out,&bytes,flushing?NULL:stream+at,size-at,AV_NOPTS_VALUE,AV_NOPTS_VALUE,0);REQUIRE(used>=0);at+=used;
        if(bytes){check_au(out,bytes,aus++);packet->data=out;packet->size=bytes;REQUIRE(avcodec_send_packet(codec,packet)>=0);
            while(avcodec_receive_frame(codec,frame)==0){decoded_picture(frame,decoded++);av_frame_unref(frame);}}
        if(flushing&&!bytes)break;
        REQUIRE(used||bytes);
    }
    REQUIRE(avcodec_send_packet(codec,NULL)>=0);while(avcodec_receive_frame(codec,frame)==0){decoded_picture(frame,decoded++);av_frame_unref(frame);}
    if(aus!=2||decoded!=2)fprintf(stderr,"%s packed stream: %d access units, %d decoded frames (expected 2 each)\n",hevc?"HEVC":"H264",aus,decoded);
    REQUIRE(aus==2&&decoded==2);
    av_packet_free(&packet);av_frame_free(&frame);avcodec_free_context(&codec);av_parser_close(parser);
}
static void unsupported_temporal_mvp(struct encoder *e) {
    VAEncSequenceParameterBufferHEVC sequence={0};sequence.seq_fields.bits.sps_temporal_mvp_enabled_flag=1;
    VAEncSliceParameterBufferHEVC slice={0};slice.slice_type=2;slice.slice_fields.bits.slice_temporal_mvp_enabled_flag=1;
    for(int i=0;i<2;i++){
        begin(e,0);
        VABufferID id=i?buffer(e,VAEncSliceParameterBufferType,&slice,sizeof slice):buffer(e,VAEncSequenceParameterBufferType,&sequence,sizeof sequence);
        REQUIRE(vaRenderPicture(d,e->context,&id,1)==VA_STATUS_ERROR_UNIMPLEMENTED);CHECK(vaDestroyBuffer(d,id));
        REQUIRE(vaEndPicture(d,e->context)!=VA_STATUS_SUCCESS);
    }
}
static void malformed(struct encoder *e) {
    for(int test=0;test<6;test++) {
        begin(e,0);VAEncPackedHeaderParameterBuffer p={.type=VAEncPackedHeaderRawData,.bit_length=64,.has_emulation_bytes=1};
        unsigned char bad[]={0,0,1,6,0,0,3,4};if(hevc){bad[3]=78;bad[4]=1;}
        if(test==0)p.type=VAEncPackedHeaderSlice;
        if(test==1)p.bit_length=sizeof bad*8+8;
        if(test==2)p.bit_length=7;
        VABufferID param=buffer(e,VAEncPackedHeaderParameterBufferType,&p,sizeof p),data=buffer(e,VAEncPackedHeaderDataBufferType,bad,sizeof bad);
        VAStatus status;
        if(test==5)status=vaRenderPicture(d,e->context,&data,1);
        else {status=vaRenderPicture(d,e->context,&param,1);if(status==VA_STATUS_SUCCESS&&test!=4)status=vaRenderPicture(d,e->context,&data,1);}
        if(test!=4)REQUIRE(status!=VA_STATUS_SUCCESS);
        CHECK(vaDestroyBuffer(d,param));CHECK(vaDestroyBuffer(d,data));
        REQUIRE(vaEndPicture(d,e->context)!=VA_STATUS_SUCCESS);
    }
}
static unsigned parameter_kind(void) { return requested&VA_ENC_PACKED_HEADER_SEQUENCE?VAEncPackedHeaderSequence:VAEncPackedHeaderPicture; }
static void load_failure_recovery(struct encoder *e,const unsigned char *sets,size_t size) {
    VASurfaceID original=e->surface,rgb;
    CHECK(vaCreateSurfaces(d,VA_RT_FORMAT_RGB32,W,H,&rgb,1,NULL,0));e->surface=rgb;begin(e,0);packed(e,parameter_kind(),sets,size,1);
    // The CPU RGB picture is not an encoder input format. Reject it before
    // installing syntax/picture; the following valid picture must remain usable.
    REQUIRE(vaEndPicture(d,e->context)!=VA_STATUS_SUCCESS);e->surface=original;CHECK(vaDestroySurfaces(d,&rgb,1));
}
static void driver_periodic_idr(void) {
    unsigned masks[]={0,VA_ENC_PACKED_HEADER_MISC,VA_ENC_PACKED_HEADER_RAW_DATA};period=3;
    for(unsigned m=0;m<sizeof masks/sizeof *masks;m++) {
        struct encoder e;create(&e,masks[m]);
        for(int frame=0;frame<8;frame++) {
            begin(&e,frame);if(masks[m])sei(&e,0,frame,VAEncPackedHeaderRawData);
            size_t n;unsigned char *bytes=end(&e,&n);int idr=0;
            for(size_t at=0;at<n;){int p=prefix(bytes,n,at);REQUIRE(p);size_t from=at+p,next=from;while(next<n&&!prefix(bytes,n,next))next++;int type=hevc?(bytes[from]>>1)&63:bytes[from]&31;idr|=hevc?(type==19||type==20):type==5;at=next;}
            REQUIRE(idr==(frame%3==0));free(bytes);
        }
        destroy(&e);
    }
    period=120;
}
static void raw_parameter_failure(const unsigned char *sets,size_t size) {
    struct encoder e;create(&e,VA_ENC_PACKED_HEADER_RAW_DATA);begin(&e,0);packed(&e,VAEncPackedHeaderRawData,sets,size,1);
    VAEncPictureParameterBufferH264 bad={0};bad.coded_buf=e.coded;bad.pic_init_qp=29;bad.frame_num=1;bad.CurrPic.TopFieldOrderCnt=2;bad.pic_fields.bits.idr_pic_flag=1;bad.pic_fields.bits.reference_pic_flag=1;
    render(&e,VAEncPictureParameterBufferType,&bad,sizeof bad);REQUIRE(vaEndPicture(d,e.context)!=VA_STATUS_SUCCESS);
    unsigned char *stream=calloc(1,W*H*8+AV_INPUT_BUFFER_PADDING_SIZE);size_t total=0;
    for(int frame=0;frame<2;frame++){begin(&e,frame);sei(&e,0,frame,VAEncPackedHeaderRawData);size_t n;unsigned char *bytes=end(&e,&n);REQUIRE(total+n<W*H*8);memcpy(stream+total,bytes,n);total+=n;free(bytes);}
    parse_and_decode(stream,total);free(stream);destroy(&e);
}
static void nonreference_picture(struct encoder *e) {
    begin(e,1);
    VAEncPictureParameterBufferH264 p={0};p.coded_buf=e->coded;p.pic_init_qp=29;p.frame_num=1;p.CurrPic.TopFieldOrderCnt=1;
    p.pic_fields.bits.entropy_coding_mode_flag=1;p.pic_fields.bits.transform_8x8_mode_flag=1;
    render(e,VAEncPictureParameterBufferType,&p,sizeof p);
    REQUIRE(vaEndPicture(d,e->context)==VA_STATUS_ERROR_UNIMPLEMENTED);
}
int main(int argc,char **argv) {
    if(argc!=4&&argc!=5)return 2;
    chroma444=!strcmp(argv[2],"hevc444")||!strcmp(argv[2],"hevc44410");depth=!strcmp(argv[2],"hevc44410")?10:8;hevc=chroma444||!strcmp(argv[2],"hevc");
    requested=argc==5?strtoul(argv[4],NULL,0):VA_ENC_PACKED_HEADER_SEQUENCE|VA_ENC_PACKED_HEADER_PICTURE|VA_ENC_PACKED_HEADER_MISC|VA_ENC_PACKED_HEADER_RAW_DATA;int fd=open(argv[1],O_RDWR);d=vaGetDisplayDRM(fd);int major,minor;CHECK(vaInitialize(d,&major,&minor));
    if(argc==4&&!chroma444)driver_periodic_idr();
    struct encoder native;create(&native,0);begin(&native,0);size_t size;unsigned char *sample=end(&native,&size),*sets=malloc(size);size_t sets_size=parameters(sample,size,sets);REQUIRE(sets_size);free(sample);destroy(&native);
    if(argc==4&&!hevc)raw_parameter_failure(sets,sets_size);
    struct encoder client;create(&client,requested);if(!chroma444)load_failure_recovery(&client,sets,sets_size);
    if(hevc&&!chroma444)unsupported_temporal_mvp(&client);
    unsigned char *stream=calloc(1,W*H*8+AV_INPUT_BUFFER_PADDING_SIZE);size_t total=0;
    for(int frame=0;frame<2;frame++) {
        if(frame&&!hevc)nonreference_picture(&client);
        begin(&client,frame);
        if(hevc)sei(&client,1,frame,VAEncPackedHeaderRawData); // Submitted early on purpose; belongs after every VCL.
        if(!frame)packed(&client,parameter_kind(),sets,sets_size,1);
        if(hevc&&!frame){unsigned char aud[]={0,0,1,70,1,0x10};packed(&client,VAEncPackedHeaderRawData,aud,sizeof aud,1);}
        sei(&client,0,frame,!frame?0x80000001u:VAEncPackedHeaderRawData);
        unsigned char *bytes=end(&client,&size);REQUIRE(total+size<W*H*8);memcpy(stream+total,bytes,size);total+=size;free(bytes);
    }
    parse_and_decode(stream,total);FILE *out=fopen(argv[3],"wb");REQUIRE(out);REQUIRE(fwrite(stream,1,total,out)==total);fclose(out);
    malformed(&client);destroy(&client);free(sets);free(stream);CHECK(vaTerminate(d));close(fd);puts("packed lifetime, validation, parser AU ownership and software decode: ok");return 0;
}

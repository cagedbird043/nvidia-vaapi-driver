// Independent GBM/EGL RGB producer -> DRM PRIME -> VA VideoProc -> H.264 -> software decode.
// Pixels are produced exclusively by GL, never by vaPutImage or a self-exported VA surface.
#define EGL_EGLEXT_PROTOTYPES
#define GL_GLEXT_PROTOTYPES
#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES3/gl3.h>
#include <GLES2/gl2ext.h>
#include <gbm.h>
#include <drm_fourcc.h>
#include <va/va.h>
#include <va/va_drm.h>
#include <va/va_drmcommon.h>
#include <va/va_vpp.h>
#include <va/va_enc_h264.h>
#include <libavcodec/avcodec.h>
#include <libavutil/error.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#define W 640
#define H 360
#define FRAMES 4
#define REQUIRE(x) do {if(!(x)){fprintf(stderr,"%s:%d: %s\n",__FILE__,__LINE__,#x);exit(1);}} while(0)
#define CHECK(x) do{VAStatus s_=(x);if(s_){fprintf(stderr,"%s: %s\n",#x,vaErrorStr(s_));exit(1);}}while(0)
static void rgb(int frame,int quadrant,int c[3]) {
    int values[4][3]={{20+frame*40,70+frame*20,170-frame*30},{200-frame*30,30+frame*40,70+frame*20},
                     {60+frame*50,160-frame*20,25+frame*30},{130-frame*25,90+frame*30,220-frame*50}};
    memcpy(c,values[quadrant],sizeof values[0]);
}
static void expect_frame(AVFrame *frame,int index) {
    REQUIRE(index<FRAMES&&frame->width==W&&frame->height==H&&frame->format==AV_PIX_FMT_YUV420P);
    for(int q=0;q<4;q++) {
        int c[3];rgb(index,q,c);double y=(.2126*c[0]+.7152*c[1]+.0722*c[2])/255.;
        double u=((c[2]/255.-y)/(2*(1-.0722))),v=((c[0]/255.-y)/(2*(1-.2126)));
        int want[3]={(int)(16+219*y+.5),(int)(128+224*u+.5),(int)(128+224*v+.5)};
        int x=(q&1)?W*3/4:W/4,yy=(q&2)?H*3/4:H/4;
        for(int p=0;p<3;p++) {
            int got=frame->data[p][(size_t)(p?yy/2:yy)*frame->linesize[p]+(p?x/2:x)];
            if(abs(got-want[p])>12){fprintf(stderr,"frame %d quadrant %d plane %d: %d expected %d\n",index,q,p,got,want[p]);exit(1);}
        }
    }
}
static VABufferID make(VADisplay d,VAContextID ctx,int type,const void *data,size_t size) {
    VABufferID b;CHECK(vaCreateBuffer(d,ctx,type,size,1,(void *)data,&b));return b;
}
int main(int argc,char **argv) {
    if(argc!=3)return 2;
    int producer_fd=open(argv[1],O_RDWR),consumer_fd=open(argv[1],O_RDWR);REQUIRE(producer_fd>=0&&consumer_fd>=0);
    struct gbm_device *gbm=gbm_create_device(producer_fd);REQUIRE(gbm);
    PFNEGLGETPLATFORMDISPLAYEXTPROC platform=(void *)eglGetProcAddress("eglGetPlatformDisplayEXT");REQUIRE(platform);
    EGLDisplay egl=platform(EGL_PLATFORM_GBM_KHR,gbm,NULL);REQUIRE(eglInitialize(egl,NULL,NULL));REQUIRE(eglBindAPI(EGL_OPENGL_ES_API));
    EGLint context_attrs[]={EGL_CONTEXT_CLIENT_VERSION,3,EGL_NONE};EGLContext context=eglCreateContext(egl,EGL_NO_CONFIG_KHR,EGL_NO_CONTEXT,context_attrs);REQUIRE(context!=EGL_NO_CONTEXT);
    REQUIRE(eglMakeCurrent(egl,EGL_NO_SURFACE,EGL_NO_SURFACE,context));
    PFNEGLQUERYDMABUFMODIFIERSEXTPROC query=(void *)eglGetProcAddress("eglQueryDmaBufModifiersEXT");REQUIRE(query);
    EGLint count=0;REQUIRE(query(egl,DRM_FORMAT_XRGB8888,0,NULL,NULL,&count)&&count>0);
    uint64_t *modifiers=calloc(count,sizeof *modifiers);EGLBoolean *external=calloc(count,sizeof *external);REQUIRE(modifiers&&external);
    REQUIRE(query(egl,DRM_FORMAT_XRGB8888,count,modifiers,external,&count));int renderable=0;
    for(int i=0;i<count;i++) {
        int supported=modifiers[i]==DRM_FORMAT_MOD_LINEAR;
        for(int height=0;height<=5;height++)supported|=modifiers[i]==DRM_FORMAT_MOD_NVIDIA_BLOCK_LINEAR_2D(0,1,2,0x06,height);
        if(!external[i]&&supported)modifiers[renderable++]=modifiers[i];
    }
    REQUIRE(renderable>0);
    struct gbm_bo *bo=gbm_bo_create_with_modifiers2(gbm,W,H,DRM_FORMAT_XRGB8888,modifiers,renderable,GBM_BO_USE_RENDERING);REQUIRE(bo);free(modifiers);free(external);
    REQUIRE(gbm_bo_get_plane_count(bo)==1);int fd=gbm_bo_get_fd(bo);REQUIRE(fd>=0);off_t size=lseek(fd,0,SEEK_END);REQUIRE(size>0&&(uint64_t)size<=UINT32_MAX);
    uint64_t modifier=gbm_bo_get_modifier(bo);uint32_t pitch=gbm_bo_get_stride_for_plane(bo,0),offset=gbm_bo_get_offset(bo,0);
    EGLAttrib attrs[]={EGL_WIDTH,W,EGL_HEIGHT,H,EGL_LINUX_DRM_FOURCC_EXT,DRM_FORMAT_XRGB8888,EGL_DMA_BUF_PLANE0_FD_EXT,fd,
        EGL_DMA_BUF_PLANE0_OFFSET_EXT,offset,EGL_DMA_BUF_PLANE0_PITCH_EXT,pitch,EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT,(uint32_t)modifier,
        EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT,(uint32_t)(modifier>>32),EGL_NONE};
    EGLImage image=eglCreateImage(egl,EGL_NO_CONTEXT,EGL_LINUX_DMA_BUF_EXT,NULL,attrs);REQUIRE(image);
    PFNGLEGLIMAGETARGETTEXTURE2DOESPROC image_texture=(void *)eglGetProcAddress("glEGLImageTargetTexture2DOES");REQUIRE(image_texture);
    GLuint texture,fbo;glGenTextures(1,&texture);glBindTexture(GL_TEXTURE_2D,texture);image_texture(GL_TEXTURE_2D,image);
    glGenFramebuffers(1,&fbo);glBindFramebuffer(GL_FRAMEBUFFER,fbo);glFramebufferTexture2D(GL_FRAMEBUFFER,GL_COLOR_ATTACHMENT0,GL_TEXTURE_2D,texture,0);REQUIRE(glCheckFramebufferStatus(GL_FRAMEBUFFER)==GL_FRAMEBUFFER_COMPLETE);
    VADisplay d=vaGetDisplayDRM(consumer_fd);int major,minor;CHECK(vaInitialize(d,&major,&minor));
    VADRMPRIMESurfaceDescriptor desc={.fourcc=VA_FOURCC_BGRX,.width=W,.height=H,.num_objects=1,.num_layers=1};
    desc.objects[0].fd=fd;desc.objects[0].size=size;desc.objects[0].drm_format_modifier=modifier;
    desc.layers[0].drm_format=DRM_FORMAT_XRGB8888;desc.layers[0].num_planes=1;desc.layers[0].pitch[0]=pitch;desc.layers[0].offset[0]=offset;
    VASurfaceAttrib import_attrs[]={{.type=VASurfaceAttribMemoryType,.flags=VA_SURFACE_ATTRIB_SETTABLE,.value={.type=VAGenericValueTypeInteger,.value.i=VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2}},
        {.type=VASurfaceAttribExternalBufferDescriptor,.flags=VA_SURFACE_ATTRIB_SETTABLE,.value={.type=VAGenericValueTypePointer,.value.p=&desc}}};
    VASurfaceID source,target;CHECK(vaCreateSurfaces(d,VA_RT_FORMAT_RGB32,W,H,&source,1,import_attrs,2));close(fd);
    CHECK(vaCreateSurfaces(d,VA_RT_FORMAT_YUV420,W,H,&target,1,NULL,0));
    VAConfigID vpp_config,enc_config;VAContextID vpp,enc;
    CHECK(vaCreateConfig(d,VAProfileNone,VAEntrypointVideoProc,NULL,0,&vpp_config));CHECK(vaCreateContext(d,vpp_config,W,H,0,NULL,0,&vpp));
    VAConfigAttrib enc_attrs[]={{VAConfigAttribRTFormat,VA_RT_FORMAT_YUV420},{VAConfigAttribRateControl,VA_RC_CQP}};
    CHECK(vaCreateConfig(d,VAProfileH264High,VAEntrypointEncSlice,enc_attrs,2,&enc_config));CHECK(vaCreateContext(d,enc_config,W,H,VA_PROGRESSIVE,&target,1,&enc));
    VABufferID coded=make(d,enc,VAEncCodedBufferType,NULL,W*H*4);
    AVCodecContext *decoder=avcodec_alloc_context3(avcodec_find_decoder(AV_CODEC_ID_H264));decoder->err_recognition=AV_EF_EXPLODE;REQUIRE(avcodec_open2(decoder,decoder->codec,NULL)>=0);
    AVFrame *decoded=av_frame_alloc();AVPacket *packet=av_packet_alloc();int got=0;FILE *out=fopen(argv[2],"wb");REQUIRE(out);
    for(int n=0;n<FRAMES;n++) {
        glBindFramebuffer(GL_FRAMEBUFFER,fbo);glEnable(GL_SCISSOR_TEST);
        for(int q=0;q<4;q++){int c[3];rgb(n,q,c);glScissor(q&1?W/2:0,q&2?H/2:0,W/2,H/2);glClearColor(c[0]/255.f,c[1]/255.f,c[2]/255.f,1);glClear(GL_COLOR_BUFFER_BIT);}
        glDisable(GL_SCISSOR_TEST);glFinish();REQUIRE(glGetError()==GL_NO_ERROR);
        VAProcPipelineParameterBuffer pipeline={.surface=source,.surface_color_standard=VAProcColorStandardBT709,.output_color_standard=VAProcColorStandardBT709};
        pipeline.input_color_properties.color_range=VA_SOURCE_RANGE_FULL;pipeline.output_color_properties.color_range=VA_SOURCE_RANGE_REDUCED;
        VABufferID operation=make(d,vpp,VAProcPipelineParameterBufferType,&pipeline,sizeof pipeline);
        CHECK(vaBeginPicture(d,vpp,target));CHECK(vaRenderPicture(d,vpp,&operation,1));CHECK(vaDestroyBuffer(d,operation));CHECK(vaEndPicture(d,vpp));CHECK(vaSyncSurface(d,target));
        VAEncSequenceParameterBufferH264 s={0};s.level_idc=40;s.intra_period=120;s.intra_idr_period=120;s.ip_period=1;s.max_num_ref_frames=1;s.picture_width_in_mbs=(W+15)/16;s.picture_height_in_mbs=(H+15)/16;
        s.seq_fields.bits.chroma_format_idc=1;s.seq_fields.bits.frame_mbs_only_flag=1;s.frame_cropping_flag=1;s.frame_crop_bottom_offset=(((H+15)/16)*16-H)/2;
        VAEncPictureParameterBufferH264 p={0};p.coded_buf=coded;p.pic_init_qp=26;p.frame_num=n;p.pic_fields.bits.idr_pic_flag=!n;p.pic_fields.bits.reference_pic_flag=1;
        VAEncSliceParameterBufferH264 sl={0};sl.num_macroblocks=((W+15)/16)*((H+15)/16);sl.slice_type=n?0:2;
        VABufferID params[]={make(d,enc,VAEncSequenceParameterBufferType,&s,sizeof s),make(d,enc,VAEncPictureParameterBufferType,&p,sizeof p),make(d,enc,VAEncSliceParameterBufferType,&sl,sizeof sl)};
        CHECK(vaBeginPicture(d,enc,target));CHECK(vaRenderPicture(d,enc,params,3));for(int i=0;i<3;i++)CHECK(vaDestroyBuffer(d,params[i]));CHECK(vaEndPicture(d,enc));CHECK(vaSyncSurface(d,target));
        VACodedBufferSegment *segment;CHECK(vaMapBuffer(d,coded,(void **)&segment));size_t bytes=0;for(VACodedBufferSegment*b=segment;b;b=b->next)bytes+=b->size;
        REQUIRE(av_new_packet(packet,bytes)>=0);size_t at=0;for(VACodedBufferSegment*b=segment;b;b=b->next){memcpy(packet->data+at,b->buf,b->size);at+=b->size;}
        CHECK(vaUnmapBuffer(d,coded));REQUIRE(fwrite(packet->data,1,bytes,out)==bytes);REQUIRE(avcodec_send_packet(decoder,packet)>=0);av_packet_unref(packet);
        while(avcodec_receive_frame(decoder,decoded)==0){expect_frame(decoded,got++);av_frame_unref(decoded);}
    }
    REQUIRE(avcodec_send_packet(decoder,NULL)>=0);while(avcodec_receive_frame(decoder,decoded)==0){expect_frame(decoded,got++);av_frame_unref(decoded);}REQUIRE(got==FRAMES);
    fclose(out);av_frame_free(&decoded);av_packet_free(&packet);avcodec_free_context(&decoder);
    CHECK(vaDestroyBuffer(d,coded));CHECK(vaDestroyContext(d,enc));CHECK(vaDestroyContext(d,vpp));CHECK(vaDestroyConfig(d,enc_config));CHECK(vaDestroyConfig(d,vpp_config));
    CHECK(vaDestroySurfaces(d,&target,1));CHECK(vaDestroySurfaces(d,&source,1));CHECK(vaTerminate(d));
    glDeleteFramebuffers(1,&fbo);glDeleteTextures(1,&texture);eglDestroyImage(egl,image);eglMakeCurrent(egl,EGL_NO_SURFACE,EGL_NO_SURFACE,EGL_NO_CONTEXT);eglDestroyContext(egl,context);eglTerminate(egl);gbm_bo_destroy(bo);gbm_device_destroy(gbm);close(consumer_fd);close(producer_fd);
    printf("independent EGL RGB modifier %#llx pitch %u offset %u extent %lld -> VPP -> H264: %d frames, colours/order verified\n",(unsigned long long)modifier,pitch,offset,(long long)size,got);return 0;
}

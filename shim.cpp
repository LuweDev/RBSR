// C ABI over the vendor encoder SDKs (NVENC, AMF, VPL) and GameInput.
// SPDX-License-Identifier: GPL-3.0-or-later
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <d3d11.h>

#include <atomic>
#include <cstdarg>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <mutex>
#include <string>
#include <vector>

#include <nvEncodeAPI.h>

#include "public/include/components/VideoEncoderAV1.h"
#include "public/include/components/VideoEncoderHEVC.h"
#include "public/include/components/VideoEncoderVCE.h"
#include "public/include/core/Factory.h"

#define ONEVPL_EXPERIMENTAL
#include <vpl/mfx.h>

#include <GameInput.h>

extern "C" {

struct IrEncConfig {
    int32_t vendor;    // 1 nvenc, 2 amf, 3 vpl
    int32_t codec;     // 0 h264, 1 hevc, 2 av1
    uint32_t width, height, fps;
    uint32_t bitrate_kbps, max_bitrate_kbps;
    uint32_t gop_frames;
    int32_t quality;   // 0 speed, 1 balanced, 2 quality
};

// Called once per packet, on the thread that called ir_enc_encode / ir_enc_flush.
typedef void (*IrPacketFn)(void* user, const uint8_t* data, size_t size, int32_t keyframe, uint64_t frame_idx);

}  // extern "C"

namespace {

void setErr(char* err, int len, const char* fmt, ...) {
    if (!err || len <= 0) return;
    va_list ap;
    va_start(ap, fmt);
    std::vsnprintf(err, (size_t)len, fmt, ap);
    va_end(ap);
}

struct Encoder {
    virtual ~Encoder() = default;
    virtual bool encode(int slot, uint64_t idx, bool key) = 0;
    virtual void flush() = 0;
    IrPacketFn cb = nullptr;
    void* user = nullptr;
    IrEncConfig cfg{};
    std::vector<ID3D11Texture2D*> pool;
    std::string lastError;
    void emit(const uint8_t* d, size_t n, bool key, uint64_t idx) { cb(user, d, n, key ? 1 : 0, idx); }
};

// ------------------------------------------------------------------------------------------------ NVENC
struct Nvenc final : Encoder {
    HMODULE lib = nullptr;
    NV_ENCODE_API_FUNCTION_LIST fn{};
    void* enc = nullptr;
    NV_ENC_CONFIG config{};
    std::vector<NV_ENC_REGISTERED_PTR> registered;
    void* output = nullptr;

    ~Nvenc() override {
        if (enc) {
            for (auto r : registered) fn.nvEncUnregisterResource(enc, r);
            if (output) fn.nvEncDestroyBitstreamBuffer(enc, output);
            fn.nvEncDestroyEncoder(enc);
        }
        if (lib) FreeLibrary(lib);
    }

    bool fail(NVENCSTATUS s, const char* what, char* err, int len) {
        const char* last = (enc && fn.nvEncGetLastErrorString) ? fn.nvEncGetLastErrorString(enc) : "";
        setErr(err, len, "NVENC %s failed (%d) %s", what, (int)s, last ? last : "");
        return false;
    }

    bool init(ID3D11Device* dev, char* err, int len) {
        lib = LoadLibraryW(L"nvEncodeAPI64.dll");
        if (!lib) { setErr(err, len, "nvEncodeAPI64.dll not found"); return false; }
        using GetMaxFn = NVENCSTATUS(NVENCAPI*)(uint32_t*);
        using CreateFn = NVENCSTATUS(NVENCAPI*)(NV_ENCODE_API_FUNCTION_LIST*);
        auto getMax = (GetMaxFn)GetProcAddress(lib, "NvEncodeAPIGetMaxSupportedVersion");
        auto create = (CreateFn)GetProcAddress(lib, "NvEncodeAPICreateInstance");
        if (!getMax || !create) { setErr(err, len, "NVENC entry points missing"); return false; }
        uint32_t driverVer = 0;
        getMax(&driverVer);
        const uint32_t needVer = (NVENCAPI_MAJOR_VERSION << 4) | NVENCAPI_MINOR_VERSION;
        if (driverVer < needVer) {
            setErr(err, len, "NVIDIA driver too old (API %u.%u, need %u.%u)", driverVer >> 4, driverVer & 15, needVer >> 4, needVer & 15);
            return false;
        }
        fn.version = NV_ENCODE_API_FUNCTION_LIST_VER;
        NVENCSTATUS st = create(&fn);
        if (st != NV_ENC_SUCCESS) return fail(st, "CreateInstance", err, len);

        NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS sp{};
        sp.version = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER;
        sp.device = dev;
        sp.deviceType = NV_ENC_DEVICE_TYPE_DIRECTX;
        sp.apiVersion = NVENCAPI_VERSION;
        if ((st = fn.nvEncOpenEncodeSessionEx(&sp, &enc)) != NV_ENC_SUCCESS) { enc = nullptr; return fail(st, "OpenEncodeSession", err, len); }

        GUID codec = cfg.codec == 1 ? NV_ENC_CODEC_HEVC_GUID : cfg.codec == 2 ? NV_ENC_CODEC_AV1_GUID : NV_ENC_CODEC_H264_GUID;
        GUID preset = cfg.quality == 0 ? NV_ENC_PRESET_P2_GUID : cfg.quality == 2 ? NV_ENC_PRESET_P6_GUID : NV_ENC_PRESET_P4_GUID;
        NV_ENC_TUNING_INFO tuning = NV_ENC_TUNING_INFO_HIGH_QUALITY;

        NV_ENC_PRESET_CONFIG pc{};
        pc.version = NV_ENC_PRESET_CONFIG_VER;
        pc.presetCfg.version = NV_ENC_CONFIG_VER;
        if ((st = fn.nvEncGetEncodePresetConfigEx(enc, codec, preset, tuning, &pc)) != NV_ENC_SUCCESS) return fail(st, "GetPresetConfig", err, len);
        config = pc.presetCfg;
        config.version = NV_ENC_CONFIG_VER;
        config.gopLength = cfg.gop_frames;
        config.frameIntervalP = 1;   // no B-frames
        auto& rc = config.rcParams;
        rc.multiPass = NV_ENC_MULTI_PASS_DISABLED;
        rc.enableLookahead = 0;
        rc.lookaheadDepth = 0;
        rc.enableAQ = 0;
        rc.enableTemporalAQ = 0;
        rc.rateControlMode = NV_ENC_PARAMS_RC_VBR;
        rc.averageBitRate = cfg.bitrate_kbps * 1000u;
        rc.maxBitRate = cfg.max_bitrate_kbps * 1000u;
        if (codec == NV_ENC_CODEC_H264_GUID) {
            auto& h = config.encodeCodecConfig.h264Config;
            h.idrPeriod = cfg.gop_frames;
            h.repeatSPSPPS = 1;
            h.h264VUIParameters.videoSignalTypePresentFlag = 1;
            h.h264VUIParameters.videoFormat = NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
            h.h264VUIParameters.videoFullRangeFlag = 0;
            h.h264VUIParameters.colourDescriptionPresentFlag = 1;
            h.h264VUIParameters.colourPrimaries = NV_ENC_VUI_COLOR_PRIMARIES_BT709;
            h.h264VUIParameters.transferCharacteristics = NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
            h.h264VUIParameters.colourMatrix = NV_ENC_VUI_MATRIX_COEFFS_BT709;
        } else if (codec == NV_ENC_CODEC_HEVC_GUID) {
            auto& h = config.encodeCodecConfig.hevcConfig;
            h.idrPeriod = cfg.gop_frames;
            h.repeatSPSPPS = 1;
        } else {
            auto& a = config.encodeCodecConfig.av1Config;
            a.idrPeriod = cfg.gop_frames;
            a.repeatSeqHdr = 1;
            a.colorPrimaries = NV_ENC_VUI_COLOR_PRIMARIES_BT709;
            a.transferCharacteristics = NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
            a.matrixCoefficients = NV_ENC_VUI_MATRIX_COEFFS_BT709;
            a.colorRange = 0;
        }

        NV_ENC_INITIALIZE_PARAMS ip{};
        ip.version = NV_ENC_INITIALIZE_PARAMS_VER;
        ip.encodeGUID = codec;
        ip.presetGUID = preset;
        ip.tuningInfo = tuning;
        ip.encodeWidth = ip.maxEncodeWidth = ip.darWidth = cfg.width;
        ip.encodeHeight = ip.maxEncodeHeight = ip.darHeight = cfg.height;
        ip.frameRateNum = cfg.fps;
        ip.frameRateDen = 1;
        ip.enablePTD = 1;
        ip.enableEncodeAsync = 0;
        ip.encodeConfig = &config;
        if ((st = fn.nvEncInitializeEncoder(enc, &ip)) != NV_ENC_SUCCESS) return fail(st, "InitializeEncoder", err, len);

        for (ID3D11Texture2D* tex : pool) {
            NV_ENC_REGISTER_RESOURCE r{};
            r.version = NV_ENC_REGISTER_RESOURCE_VER;
            r.resourceType = NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX;
            r.resourceToRegister = tex;
            r.width = cfg.width;
            r.height = cfg.height;
            r.bufferFormat = NV_ENC_BUFFER_FORMAT_NV12;
            r.bufferUsage = NV_ENC_INPUT_IMAGE;
            if ((st = fn.nvEncRegisterResource(enc, &r)) != NV_ENC_SUCCESS) return fail(st, "RegisterResource", err, len);
            registered.push_back(r.registeredResource);
        }
        NV_ENC_CREATE_BITSTREAM_BUFFER b{};
        b.version = NV_ENC_CREATE_BITSTREAM_BUFFER_VER;
        if ((st = fn.nvEncCreateBitstreamBuffer(enc, &b)) != NV_ENC_SUCCESS) return fail(st, "CreateBitstreamBuffer", err, len);
        output = b.bitstreamBuffer;
        return true;
    }

    uint64_t lastIdx = 0;
    uint64_t frames = 0;
    bool encode(int slot, uint64_t idx, bool key) override {
        NV_ENC_MAP_INPUT_RESOURCE m{};
        m.version = NV_ENC_MAP_INPUT_RESOURCE_VER;
        m.registeredResource = registered[(size_t)slot];
        NVENCSTATUS st = fn.nvEncMapInputResource(enc, &m);
        if (st != NV_ENC_SUCCESS) { lastError = "MapInputResource " + std::to_string((int)st); return false; }

        NV_ENC_PIC_PARAMS p{};
        p.version = NV_ENC_PIC_PARAMS_VER;
        p.pictureStruct = NV_ENC_PIC_STRUCT_FRAME;
        p.inputBuffer = m.mappedResource;
        p.bufferFmt = m.mappedBufferFmt;
        p.inputWidth = cfg.width;
        p.inputHeight = cfg.height;
        p.outputBitstream = output;
        p.inputTimeStamp = idx;
        if (key && frames > 0) p.encodePicFlags = NV_ENC_PIC_FLAG_FORCEIDR;  // the first frame is an IDR anyway; headers repeat on every key
        ++frames;
        st = fn.nvEncEncodePicture(enc, &p);
        bool good = true;
        uint64_t prevIdx = lastIdx; lastIdx = idx;
        if (st == NV_ENC_SUCCESS) {
            NV_ENC_LOCK_BITSTREAM lb{};
            lb.version = NV_ENC_LOCK_BITSTREAM_VER;
            lb.outputBitstream = output;
            st = fn.nvEncLockBitstream(enc, &lb);
            if (st == NV_ENC_SUCCESS) {
                emit((const uint8_t*)lb.bitstreamBufferPtr, lb.bitstreamSizeInBytes,
                     lb.pictureType == NV_ENC_PIC_TYPE_IDR || lb.pictureType == NV_ENC_PIC_TYPE_I, lb.outputTimeStamp);
                fn.nvEncUnlockBitstream(enc, output);
            } else {
                lastError = "LockBitstream " + std::to_string((int)st);
                good = false;
            }
        } else if (st != NV_ENC_ERR_NEED_MORE_INPUT) {
            lastError = "EncodePicture " + std::to_string((int)st) + " slot " + std::to_string(slot) + " idx " + std::to_string(idx) + " key " + std::to_string((int)key) + " prev " + std::to_string(prevIdx);
            if (fn.nvEncGetLastErrorString) { const char* d = fn.nvEncGetLastErrorString(enc); if (d && *d) { lastError += ": "; lastError += d; } }
            good = false;
        }
        fn.nvEncUnmapInputResource(enc, m.mappedResource);
        return good;
    }

    void flush() override {
        NV_ENC_PIC_PARAMS p{};
        p.version = NV_ENC_PIC_PARAMS_VER;
        p.encodePicFlags = NV_ENC_PIC_FLAG_EOS;
        fn.nvEncEncodePicture(enc, &p);
    }
};

// ------------------------------------------------------------------------------------------------ AMF
struct Amf final : Encoder {
    HMODULE lib = nullptr;
    amf::AMFFactory* factory = nullptr;
    amf::AMFContextPtr ctx;
    amf::AMFComponentPtr enc;

    ~Amf() override {
        if (enc) { enc->Terminate(); enc = nullptr; }
        if (ctx) { ctx->Terminate(); ctx = nullptr; }
        if (lib) FreeLibrary(lib);
    }

    template <typename T>
    void prop(const wchar_t* name, const T& v) { enc->SetProperty(name, v); }

    bool init(ID3D11Device* dev, char* err, int len) {
        lib = LoadLibraryW(AMF_DLL_NAME);
        if (!lib) { setErr(err, len, "AMF runtime not found"); return false; }
        auto initFn = (AMFInit_Fn)GetProcAddress(lib, AMF_INIT_FUNCTION_NAME);
        if (!initFn) { setErr(err, len, "AMFInit missing"); return false; }
        AMF_RESULT r = initFn(AMF_FULL_VERSION, &factory);
        if (r != AMF_OK) {
            // Name both versions so a driver older than the SDK headers is obvious in the log.
            amf_uint64 rt = 0;
            auto queryFn = (AMFQueryVersion_Fn)GetProcAddress(lib, AMF_QUERY_VERSION_FUNCTION_NAME);
            if (queryFn) queryFn(&rt);
            setErr(err, len, "AMFInit failed (%d): runtime %u.%u.%u, built for %u.%u.%u", (int)r,
                   (unsigned)AMF_GET_MAJOR_VERSION(rt), (unsigned)AMF_GET_MINOR_VERSION(rt), (unsigned)AMF_GET_SUBMINOR_VERSION(rt),
                   (unsigned)AMF_VERSION_MAJOR, (unsigned)AMF_VERSION_MINOR, (unsigned)AMF_VERSION_RELEASE);
            return false;
        }
        if ((r = factory->CreateContext(&ctx)) != AMF_OK) { setErr(err, len, "AMF CreateContext (%d)", (int)r); return false; }
        if ((r = ctx->InitDX11(dev)) != AMF_OK) { setErr(err, len, "AMF InitDX11 (%d)", (int)r); return false; }
        const wchar_t* id = cfg.codec == 1 ? AMFVideoEncoder_HEVC : cfg.codec == 2 ? AMFVideoEncoder_AV1 : AMFVideoEncoderVCE_AVC;
        if ((r = factory->CreateComponent(ctx, id, &enc)) != AMF_OK) { setErr(err, len, "AMF CreateComponent (%d)", (int)r); return false; }

        const amf_int64 gop = cfg.gop_frames, bps = (amf_int64)cfg.bitrate_kbps * 1000, peak = (amf_int64)cfg.max_bitrate_kbps * 1000;
        if (cfg.codec == 0) {
            prop(AMF_VIDEO_ENCODER_USAGE, AMF_VIDEO_ENCODER_USAGE_TRANSCODING);
            prop(AMF_VIDEO_ENCODER_QUALITY_PRESET, cfg.quality == 0 ? AMF_VIDEO_ENCODER_QUALITY_PRESET_SPEED
                                                   : cfg.quality == 2 ? AMF_VIDEO_ENCODER_QUALITY_PRESET_QUALITY
                                                                      : AMF_VIDEO_ENCODER_QUALITY_PRESET_BALANCED);
            prop(AMF_VIDEO_ENCODER_FRAMESIZE, ::AMFConstructSize(cfg.width, cfg.height));
            prop(AMF_VIDEO_ENCODER_FRAMERATE, ::AMFConstructRate(cfg.fps, 1));
            prop(AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD, AMF_VIDEO_ENCODER_RATE_CONTROL_METHOD_PEAK_CONSTRAINED_VBR);
            prop(AMF_VIDEO_ENCODER_TARGET_BITRATE, bps);
            prop(AMF_VIDEO_ENCODER_PEAK_BITRATE, peak);
            prop(AMF_VIDEO_ENCODER_IDR_PERIOD, gop);
            prop(AMF_VIDEO_ENCODER_HEADER_INSERTION_SPACING, gop);
            prop(AMF_VIDEO_ENCODER_B_PIC_PATTERN, (amf_int64)0);
            prop(AMF_VIDEO_ENCODER_PRE_ANALYSIS_ENABLE, false);
            prop(AMF_VIDEO_ENCODER_QUERY_TIMEOUT, (amf_int64)50);
            // Signal what the converter produces: BT.709, limited range.
            prop(AMF_VIDEO_ENCODER_OUTPUT_COLOR_PROFILE, (amf_int64)AMF_VIDEO_CONVERTER_COLOR_PROFILE_709);
            prop(AMF_VIDEO_ENCODER_OUTPUT_TRANSFER_CHARACTERISTIC, (amf_int64)AMF_COLOR_TRANSFER_CHARACTERISTIC_BT709);
            prop(AMF_VIDEO_ENCODER_OUTPUT_COLOR_PRIMARIES, (amf_int64)AMF_COLOR_PRIMARIES_BT709);
            prop(AMF_VIDEO_ENCODER_FULL_RANGE_COLOR, false);
        } else if (cfg.codec == 1) {
            prop(AMF_VIDEO_ENCODER_HEVC_USAGE, AMF_VIDEO_ENCODER_HEVC_USAGE_TRANSCODING);
            prop(AMF_VIDEO_ENCODER_HEVC_FRAMESIZE, ::AMFConstructSize(cfg.width, cfg.height));
            prop(AMF_VIDEO_ENCODER_HEVC_FRAMERATE, ::AMFConstructRate(cfg.fps, 1));
            prop(AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD, AMF_VIDEO_ENCODER_HEVC_RATE_CONTROL_METHOD_PEAK_CONSTRAINED_VBR);
            prop(AMF_VIDEO_ENCODER_HEVC_TARGET_BITRATE, bps);
            prop(AMF_VIDEO_ENCODER_HEVC_PEAK_BITRATE, peak);
            prop(AMF_VIDEO_ENCODER_HEVC_GOP_SIZE, gop);
            prop(AMF_VIDEO_ENCODER_HEVC_NUM_GOPS_PER_IDR, (amf_int64)1);
            prop(AMF_VIDEO_ENCODER_HEVC_HEADER_INSERTION_MODE, (amf_int64)AMF_VIDEO_ENCODER_HEVC_HEADER_INSERTION_MODE_IDR_ALIGNED);
            prop(AMF_VIDEO_ENCODER_HEVC_QUERY_TIMEOUT, (amf_int64)50);
        } else {
            prop(AMF_VIDEO_ENCODER_AV1_USAGE, (amf_int64)AMF_VIDEO_ENCODER_AV1_USAGE_TRANSCODING);
            prop(AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET, (amf_int64)(cfg.quality == 0 ? AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET_SPEED
                                                                  : cfg.quality == 2 ? AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET_QUALITY
                                                                                     : AMF_VIDEO_ENCODER_AV1_QUALITY_PRESET_BALANCED));
            prop(AMF_VIDEO_ENCODER_AV1_FRAMESIZE, ::AMFConstructSize(cfg.width, cfg.height));
            prop(AMF_VIDEO_ENCODER_AV1_FRAMERATE, ::AMFConstructRate(cfg.fps, 1));
            prop(AMF_VIDEO_ENCODER_AV1_ALIGNMENT_MODE, (amf_int64)AMF_VIDEO_ENCODER_AV1_ALIGNMENT_MODE_NO_RESTRICTIONS);
            prop(AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_METHOD, (amf_int64)AMF_VIDEO_ENCODER_AV1_RATE_CONTROL_METHOD_PEAK_CONSTRAINED_VBR);
            prop(AMF_VIDEO_ENCODER_AV1_TARGET_BITRATE, bps);
            prop(AMF_VIDEO_ENCODER_AV1_PEAK_BITRATE, peak);
            prop(AMF_VIDEO_ENCODER_AV1_GOP_SIZE, gop);
            prop(AMF_VIDEO_ENCODER_AV1_HEADER_INSERTION_MODE, (amf_int64)AMF_VIDEO_ENCODER_AV1_HEADER_INSERTION_MODE_KEY_FRAME_ALIGNED);
            prop(AMF_VIDEO_ENCODER_AV1_PRE_ANALYSIS_ENABLE, false);
            prop(AMF_VIDEO_ENCODER_AV1_QUERY_TIMEOUT, (amf_int64)50);
            prop(AMF_VIDEO_ENCODER_AV1_OUTPUT_COLOR_PROFILE, (amf_int64)AMF_VIDEO_CONVERTER_COLOR_PROFILE_709);
            prop(AMF_VIDEO_ENCODER_AV1_OUTPUT_TRANSFER_CHARACTERISTIC, (amf_int64)AMF_COLOR_TRANSFER_CHARACTERISTIC_BT709);
            prop(AMF_VIDEO_ENCODER_AV1_OUTPUT_COLOR_PRIMARIES, (amf_int64)AMF_COLOR_PRIMARIES_BT709);
        }
        if ((r = enc->Init(amf::AMF_SURFACE_NV12, cfg.width, cfg.height)) != AMF_OK) { setErr(err, len, "AMF encoder Init (%d)", (int)r); return false; }
        return true;
    }

    bool isKey(amf::AMFData* data) const {
        amf_int64 t = -1;
        if (cfg.codec == 0) {
            data->GetProperty(AMF_VIDEO_ENCODER_OUTPUT_DATA_TYPE, &t);
            return t == AMF_VIDEO_ENCODER_OUTPUT_DATA_TYPE_IDR || t == AMF_VIDEO_ENCODER_OUTPUT_DATA_TYPE_I;
        }
        if (cfg.codec == 1) {
            data->GetProperty(AMF_VIDEO_ENCODER_HEVC_OUTPUT_DATA_TYPE, &t);
            return t == AMF_VIDEO_ENCODER_HEVC_OUTPUT_DATA_TYPE_IDR || t == AMF_VIDEO_ENCODER_HEVC_OUTPUT_DATA_TYPE_I;
        }
        data->GetProperty(AMF_VIDEO_ENCODER_AV1_OUTPUT_FRAME_TYPE, &t);
        return t == AMF_VIDEO_ENCODER_AV1_OUTPUT_FRAME_TYPE_KEY || t == AMF_VIDEO_ENCODER_AV1_OUTPUT_FRAME_TYPE_INTRA_ONLY;
    }

    // Synchronous: no B-frames and no pre-analysis, so every input gives one output; wait for it here so the
    // input texture is free again when encode() returns.
    bool encode(int slot, uint64_t idx, bool key) override {
        amf::AMFSurfacePtr surf;
        AMF_RESULT r = ctx->CreateSurfaceFromDX11Native(pool[(size_t)slot], &surf, nullptr);
        if (r != AMF_OK) { lastError = "CreateSurfaceFromDX11Native " + std::to_string((int)r); return false; }
        const amf_pts dur = 10'000'000LL / cfg.fps;
        surf->SetPts((amf_pts)idx * dur);
        surf->SetDuration(dur);
        if (key) {
            if (cfg.codec == 0) surf->SetProperty(AMF_VIDEO_ENCODER_FORCE_PICTURE_TYPE, AMF_VIDEO_ENCODER_PICTURE_TYPE_IDR);
            else if (cfg.codec == 1) surf->SetProperty(AMF_VIDEO_ENCODER_HEVC_FORCE_PICTURE_TYPE, AMF_VIDEO_ENCODER_HEVC_PICTURE_TYPE_IDR);
            else surf->SetProperty(AMF_VIDEO_ENCODER_AV1_FORCE_FRAME_TYPE, AMF_VIDEO_ENCODER_AV1_FORCE_FRAME_TYPE_KEY);
        }
        for (int tries = 0;; ++tries) {
            r = enc->SubmitInput(surf);
            if (r == AMF_OK) break;
            if (r == AMF_INPUT_FULL && tries < 200) { drainOne(5); continue; }
            lastError = "SubmitInput " + std::to_string((int)r);
            return false;
        }
        return drainOne(1000);
    }

    bool drainOne(int timeoutMs) {
        const ULONGLONG end = GetTickCount64() + (ULONGLONG)timeoutMs;
        for (;;) {
            amf::AMFDataPtr data;
            AMF_RESULT r = enc->QueryOutput(&data);   // blocks up to QUERY_TIMEOUT
            if (r == AMF_OK && data) {
                amf::AMFBufferPtr buf(data);
                emit((const uint8_t*)buf->GetNative(), buf->GetSize(), isKey(data), (uint64_t)(data->GetPts() / (10'000'000LL / cfg.fps)));
                return true;
            }
            if (r != AMF_OK && r != AMF_REPEAT) { lastError = "QueryOutput " + std::to_string((int)r); return false; }
            if (GetTickCount64() > end) return true;
        }
    }

    void flush() override {
        enc->Drain();
        for (int i = 0; i < 16; ++i) {
            amf::AMFDataPtr data;
            AMF_RESULT r = enc->QueryOutput(&data);
            if (r == AMF_EOF) break;
            if (r == AMF_OK && data) {
                amf::AMFBufferPtr buf(data);
                emit((const uint8_t*)buf->GetNative(), buf->GetSize(), isKey(data), (uint64_t)(data->GetPts() / (10'000'000LL / cfg.fps)));
            }
        }
    }
};

// ------------------------------------------------------------------------------------------------ Intel VPL
struct Vpl final : Encoder {
    mfxLoader loader = nullptr;
    mfxSession session = nullptr;
    mfxMemoryInterface* mem = nullptr;
    mfxBitstream bs{};
    std::vector<mfxU8> bsData;
    uint64_t sinceKey = UINT64_MAX;
    mfxExtVideoSignalInfo vsi{};
    mfxExtBuffer* ext[1] = {};   // frames since the last keyframe this side asked for

    ~Vpl() override {
        if (session) { MFXVideoENCODE_Close(session); MFXClose(session); }
        if (loader) MFXUnload(loader);
    }

    void addFilter(const char* name, mfxU32 value) {
        mfxConfig c = MFXCreateConfig(loader);
        mfxVariant v{};
        v.Type = MFX_VARIANT_TYPE_U32;
        v.Data.U32 = value;
        MFXSetConfigFilterProperty(c, (const mfxU8*)name, v);
    }

    bool init(ID3D11Device* dev, char* err, int len) {
        loader = MFXLoad();
        if (!loader) { setErr(err, len, "MFXLoad failed"); return false; }
        addFilter("mfxImplDescription.Impl", MFX_IMPL_TYPE_HARDWARE);
        addFilter("mfxImplDescription.AccelerationMode", MFX_ACCEL_MODE_VIA_D3D11);
        mfxStatus st = MFXCreateSession(loader, 0, &session);
        if (st < MFX_ERR_NONE) { session = nullptr; setErr(err, len, "no Intel GPU runtime (%d)", (int)st); return false; }
        mfxVersion ver{};
        MFXQueryVersion(session, &ver);
        if (ver.Major < 2 || (ver.Major == 2 && ver.Minor < 10)) { setErr(err, len, "Intel runtime API %u.%u too old", ver.Major, ver.Minor); return false; }
        if ((st = MFXVideoCORE_SetHandle(session, MFX_HANDLE_D3D11_DEVICE, dev)) < MFX_ERR_NONE) { setErr(err, len, "VPL SetHandle (%d)", (int)st); return false; }

        mfxVideoParam p{};
        p.mfx.CodecId = cfg.codec == 1 ? MFX_CODEC_HEVC : cfg.codec == 2 ? MFX_CODEC_AV1 : MFX_CODEC_AVC;
        p.mfx.TargetUsage = cfg.quality == 0 ? MFX_TARGETUSAGE_BEST_SPEED : cfg.quality == 2 ? MFX_TARGETUSAGE_BEST_QUALITY : MFX_TARGETUSAGE_BALANCED;
        if (cfg.codec == 2) p.mfx.LowPower = MFX_CODINGOPTION_ON;
        const uint32_t maxKbps = cfg.max_bitrate_kbps > cfg.bitrate_kbps ? cfg.max_bitrate_kbps : cfg.bitrate_kbps;
        mfxU16 mult = (mfxU16)(maxKbps / 65535 + 1);
        p.mfx.BRCParamMultiplier = mult;
        p.mfx.RateControlMethod = MFX_RATECONTROL_VBR;
        p.mfx.TargetKbps = (mfxU16)(cfg.bitrate_kbps / mult);
        p.mfx.MaxKbps = (mfxU16)(cfg.max_bitrate_kbps / mult);
        mfxFrameInfo& fi = p.mfx.FrameInfo;
        fi.FourCC = MFX_FOURCC_NV12;
        fi.ChromaFormat = MFX_CHROMAFORMAT_YUV420;
        fi.Width = (mfxU16)((cfg.width + 15) & ~15u);
        fi.Height = (mfxU16)((cfg.height + 15) & ~15u);
        fi.CropW = (mfxU16)cfg.width;
        fi.CropH = (mfxU16)cfg.height;
        fi.FrameRateExtN = cfg.fps;
        fi.FrameRateExtD = 1;
        fi.PicStruct = MFX_PICSTRUCT_PROGRESSIVE;
        p.mfx.GopPicSize = (mfxU16)cfg.gop_frames;
        p.mfx.GopRefDist = 1;
        p.mfx.GopOptFlag = MFX_GOP_CLOSED;
        p.mfx.IdrInterval = cfg.codec == 0 ? 0 : 1;
        p.IOPattern = MFX_IOPATTERN_IN_VIDEO_MEMORY;
        // Signal what the converter produces: BT.709, limited range.
        vsi.Header.BufferId = MFX_EXTBUFF_VIDEO_SIGNAL_INFO;
        vsi.Header.BufferSz = sizeof(vsi);
        vsi.VideoFormat = 5;   // unspecified
        vsi.VideoFullRange = 0;
        vsi.ColourDescriptionPresent = 1;
        vsi.ColourPrimaries = 1;
        vsi.TransferCharacteristics = 1;
        vsi.MatrixCoefficients = 1;
        ext[0] = &vsi.Header;
        p.ExtParam = ext;
        p.NumExtParam = 1;
        p.AsyncDepth = 1;
        st = MFXVideoENCODE_Query(session, &p, &p);
        if (st < MFX_ERR_NONE) { setErr(err, len, "VPL Query (%d)", (int)st); return false; }
        if ((st = MFXVideoENCODE_Init(session, &p)) < MFX_ERR_NONE) { setErr(err, len, "VPL Init (%d)", (int)st); return false; }
        mfxVideoParam got{};
        MFXVideoENCODE_GetVideoParam(session, &got);
        size_t cap = (size_t)got.mfx.BufferSizeInKB * (got.mfx.BRCParamMultiplier ? got.mfx.BRCParamMultiplier : 1) * 1024;
        if (cap < 1024 * 1024) cap = 4 * 1024 * 1024;
        bsData.resize(cap);
        bs.Data = bsData.data();
        bs.MaxLength = (mfxU32)cap;
        if ((st = MFXGetMemoryInterface(session, &mem)) < MFX_ERR_NONE) { setErr(err, len, "VPL memory interface (%d)", (int)st); return false; }
        return true;
    }

    bool submit(mfxEncodeCtrl* ctrl, mfxFrameSurface1* surf, bool* had) {
        *had = false;
        mfxSyncPoint sync = nullptr;
        mfxStatus st;
        for (int tries = 0;; ++tries) {
            st = MFXVideoENCODE_EncodeFrameAsync(session, ctrl, surf, &bs, &sync);
            if (st == MFX_WRN_DEVICE_BUSY && tries < 1000) { Sleep(1); continue; }
            break;
        }
        if (st == MFX_ERR_MORE_DATA) return surf != nullptr;
        if (st < MFX_ERR_NONE) { lastError = "EncodeFrameAsync " + std::to_string((int)st); return false; }
        if (!sync) return true;
        if ((st = MFXVideoCORE_SyncOperation(session, sync, 1000)) < MFX_ERR_NONE) { lastError = "SyncOperation " + std::to_string((int)st); return false; }
        emit(bs.Data + bs.DataOffset, bs.DataLength, (bs.FrameType & (MFX_FRAMETYPE_IDR | MFX_FRAMETYPE_I)) != 0, (uint64_t)bs.TimeStamp);
        bs.DataLength = 0;
        bs.DataOffset = 0;
        *had = true;
        return true;
    }

    bool encode(int slot, uint64_t idx, bool key) override {
        mfxSurfaceD3D11Tex2D ext{};
        ext.SurfaceInterface.Header.SurfaceType = MFX_SURFACE_TYPE_D3D11_TEX2D;
        ext.SurfaceInterface.Header.SurfaceFlags = MFX_SURFACE_FLAG_IMPORT_SHARED;
        ext.SurfaceInterface.Header.StructSize = sizeof(mfxSurfaceD3D11Tex2D);
        ext.texture2D = pool[(size_t)slot];
        mfxFrameSurface1* surf = nullptr;
        mfxStatus st = mem->ImportFrameSurface(mem, MFX_SURFACE_COMPONENT_ENCODE, &ext.SurfaceInterface.Header, &surf);
        if (st < MFX_ERR_NONE) { lastError = "ImportFrameSurface " + std::to_string((int)st); return false; }
        surf->Data.TimeStamp = idx;
        // IdrInterval is only documented for H.264 and HEVC, so keyframes are requested on the GOP schedule here
        // too: every replay start point is then a real keyframe whatever the runtime does with AV1.
        if (sinceKey >= cfg.gop_frames) key = true;
        sinceKey = key ? 1 : sinceKey + 1;
        mfxEncodeCtrl ctrl{};
        if (key) ctrl.FrameType = MFX_FRAMETYPE_I | MFX_FRAMETYPE_IDR | MFX_FRAMETYPE_REF;
        bool had = false;
        bool good = submit(key ? &ctrl : nullptr, surf, &had);
        surf->FrameInterface->Release(surf);
        return good;
    }

    void flush() override {
        bool had = true;
        while (had && submit(nullptr, nullptr, &had)) {}
    }
};

// ------------------------------------------------------------------------------------------------ GameInput
struct Pad {
    std::mutex mu;
    IGameInput* gi = nullptr;
    GameInputCallbackToken devTok = 0, sysTok = 0, readTok = 0;
    std::vector<IGameInputDevice*> devices;
    std::atomic<uint32_t> system{0};   // bit0 Guide, bit1 Share (from the system-button callback)
    // Signalled when something the app reacts to changes (a button, a stick crossing the navigation threshold,
    // a controller arriving or leaving), so the controller thread can sleep instead of polling.
    std::atomic<HANDLE> wake{nullptr};
    std::mutex sigMu;
    IGameInputDevice* sigDev[4] = {};
    uint32_t sigVal[4] = {};
};
Pad g_pad;

void signalWake() {
    if (HANDLE h = g_pad.wake.load()) SetEvent(h);
}

// IrPadState bits, also used for the change signature below.
enum : uint32_t {
    IR_A = 1u << 0, IR_B = 1u << 1, IR_X = 1u << 2, IR_Y = 1u << 3,
    IR_UP = 1u << 4, IR_DOWN = 1u << 5, IR_LEFT = 1u << 6, IR_RIGHT = 1u << 7,
    IR_LB = 1u << 8, IR_RB = 1u << 9, IR_MENU = 1u << 10, IR_VIEW = 1u << 11,
    IR_SHARE = 1u << 12, IR_GUIDE = 1u << 13, IR_LS = 1u << 14, IR_RS = 1u << 15,
};

struct DevState {
    uint32_t buttons = 0;
    float lx = 0, ly = 0, lt = 0, rt = 0;
};

// One device's reading in the app's terms (Xbox-style gamepads, and Sony pads through their raw HID layout).
DevState readDevice(IGameInputDevice* d, IGameInputReading* r) {
    DevState o;
    GameInputGamepadState gs{};
    const GameInputDeviceInfo* info = d ? d->GetDeviceInfo() : nullptr;
    const bool sony = info && info->vendorId == 0x054c;
    if (!sony && r->GetGamepadState(&gs)) {
        const uint32_t b = gs.buttons;
        if (b & GameInputGamepadA) o.buttons |= IR_A;
        if (b & GameInputGamepadB) o.buttons |= IR_B;
        if (b & GameInputGamepadX) o.buttons |= IR_X;
        if (b & GameInputGamepadY) o.buttons |= IR_Y;
        if (b & GameInputGamepadDPadUp) o.buttons |= IR_UP;
        if (b & GameInputGamepadDPadDown) o.buttons |= IR_DOWN;
        if (b & GameInputGamepadDPadLeft) o.buttons |= IR_LEFT;
        if (b & GameInputGamepadDPadRight) o.buttons |= IR_RIGHT;
        if (b & GameInputGamepadLeftShoulder) o.buttons |= IR_LB;
        if (b & GameInputGamepadRightShoulder) o.buttons |= IR_RB;
        if (b & GameInputGamepadMenu) o.buttons |= IR_MENU;
        if (b & GameInputGamepadView) o.buttons |= IR_VIEW;
        if (b & GameInputGamepadLeftThumbstick) o.buttons |= IR_LS;
        if (b & GameInputGamepadRightThumbstick) o.buttons |= IR_RS;
        o.lx = gs.leftThumbstickX;
        o.ly = gs.leftThumbstickY;
        o.lt = gs.leftTrigger;
        o.rt = gs.rightTrigger;
        return o;
    }
    // DualSense / DualShock 4 through raw HID controller state:
    // b0 Square b1 Cross b2 Circle b3 Triangle b4 L1 b5 R1 b6 L2 b7 R2 b8 Create b9 Options b10 L3 b11 R3 b12 PS b13 Pad
    bool st[32] = {};
    uint32_t n = r->GetControllerButtonCount();
    if (n > 32) n = 32;
    if (n) r->GetControllerButtonState(n, st);
    if (sony) {
        if (st[1]) o.buttons |= IR_A;
        if (st[2]) o.buttons |= IR_B;
        if (st[0]) o.buttons |= IR_X;
        if (st[3]) o.buttons |= IR_Y;
        if (st[4]) o.buttons |= IR_LB;
        if (st[5]) o.buttons |= IR_RB;
        if (st[8]) o.buttons |= IR_SHARE;
        if (st[9]) o.buttons |= IR_MENU;
        if (st[10]) o.buttons |= IR_LS;
        if (st[11]) o.buttons |= IR_RS;
        if (st[12]) o.buttons |= IR_GUIDE;
        if (st[13]) o.buttons |= IR_VIEW;
    }
    GameInputSwitchPosition sw[2] = {};
    uint32_t ns = r->GetControllerSwitchCount();
    if (ns > 2) ns = 2;
    if (ns) r->GetControllerSwitchState(ns, sw);
    if (ns) {
        switch (sw[0]) {
        case GameInputSwitchUp: o.buttons |= IR_UP; break;
        case GameInputSwitchUpRight: o.buttons |= IR_UP | IR_RIGHT; break;
        case GameInputSwitchRight: o.buttons |= IR_RIGHT; break;
        case GameInputSwitchDownRight: o.buttons |= IR_DOWN | IR_RIGHT; break;
        case GameInputSwitchDown: o.buttons |= IR_DOWN; break;
        case GameInputSwitchDownLeft: o.buttons |= IR_DOWN | IR_LEFT; break;
        case GameInputSwitchLeft: o.buttons |= IR_LEFT; break;
        case GameInputSwitchUpLeft: o.buttons |= IR_UP | IR_LEFT; break;
        default: break;
        }
    }
    float ax[8] = {};
    uint32_t na = r->GetControllerAxisCount();
    if (na > 8) na = 8;
    if (na) r->GetControllerAxisState(na, ax);
    if (na >= 2) {
        o.lx = ax[0] * 2 - 1;
        o.ly = -(ax[1] * 2 - 1);
    }
    if (sony && na >= 5) {
        o.lt = ax[3];
        o.rt = ax[4];
    }
    return o;
}

// What the app can tell apart: the buttons, and each stick axis as left / centre / right (the overlay's
// navigation threshold is 0.55; 0.5 here so a crossing is never missed).
uint32_t signatureOf(const DevState& s) {
    auto q = [](float v) -> uint32_t { return v > 0.5f ? 1u : v < -0.5f ? 2u : 0u; };
    return s.buttons | (q(s.lx) << 16) | (q(s.ly) << 18);
}

void CALLBACK padReadingCb(GameInputCallbackToken, void*, IGameInputReading* r, bool) {
    if (!r) return;
    IGameInputDevice* d = nullptr;
    r->GetDevice(&d);
    const uint32_t sig = signatureOf(readDevice(d, r));
    bool changed = true;
    {
        // Pads that report continuously (a DualSense sends its motion sensors hundreds of times a second) only
        // wake the app when something it reacts to differs from that pad's last reading.
        std::lock_guard<std::mutex> l(g_pad.sigMu);
        int slot = -1, freeSlot = -1;
        for (int i = 0; i < 4; ++i) {
            if (g_pad.sigDev[i] == d) slot = i;
            else if (!g_pad.sigDev[i] && freeSlot < 0) freeSlot = i;
        }
        if (slot < 0) slot = freeSlot >= 0 ? freeSlot : 0;
        if (g_pad.sigDev[slot] == d && g_pad.sigVal[slot] == sig) changed = false;
        g_pad.sigDev[slot] = d;   // used only as an identity, never dereferenced
        g_pad.sigVal[slot] = sig;
    }
    if (d) d->Release();
    if (changed) signalWake();
}

void CALLBACK padDeviceCb(GameInputCallbackToken, void*, IGameInputDevice* d, uint64_t, GameInputDeviceStatus cur, GameInputDeviceStatus prev) {
    {
        std::lock_guard<std::mutex> l(g_pad.mu);
        const bool now = (cur & GameInputDeviceConnected) != 0, before = (prev & GameInputDeviceConnected) != 0;
        if (now && !before) {
            d->AddRef();
            g_pad.devices.push_back(d);
        } else if (!now && before) {
            for (size_t i = 0; i < g_pad.devices.size(); ++i)
                if (g_pad.devices[i] == d) { d->Release(); g_pad.devices.erase(g_pad.devices.begin() + (ptrdiff_t)i); break; }
            std::lock_guard<std::mutex> s(g_pad.sigMu);
            for (auto& x : g_pad.sigDev) if (x == d) x = nullptr;
        }
    }
    signalWake();
}

void CALLBACK padSystemCb(GameInputCallbackToken, void*, IGameInputDevice*, uint64_t, GameInputSystemButtons cur, GameInputSystemButtons) {
    uint32_t v = 0;
    if (cur & GameInputSystemButtonGuide) v |= 1;
    if (cur & GameInputSystemButtonShare) v |= 2;
    g_pad.system.store(v);
    signalWake();
}

}  // namespace

extern "C" {

// ---- encoders ----
void* ir_enc_create(ID3D11Device* dev, const IrEncConfig* cfg, ID3D11Texture2D** pool, int32_t poolCount, IrPacketFn cb, void* user,
                    char* err, int32_t errLen) {
    Encoder* e = nullptr;
    bool ok = false;
    try {
        if (cfg->vendor == 1) {
            auto* n = new Nvenc();
            e = n;
            n->cfg = *cfg; n->cb = cb; n->user = user; n->pool.assign(pool, pool + poolCount);
            ok = n->init(dev, err, errLen);
        } else if (cfg->vendor == 2) {
            auto* a = new Amf();
            e = a;
            a->cfg = *cfg; a->cb = cb; a->user = user; a->pool.assign(pool, pool + poolCount);
            ok = a->init(dev, err, errLen);
        } else if (cfg->vendor == 3) {
            auto* v = new Vpl();
            e = v;
            v->cfg = *cfg; v->cb = cb; v->user = user; v->pool.assign(pool, pool + poolCount);
            ok = v->init(dev, err, errLen);
        } else {
            setErr(err, errLen, "unknown encoder vendor %d", cfg->vendor);
        }
    } catch (...) {
        setErr(err, errLen, "exception while creating the encoder");
        ok = false;
    }
    if (!ok) { delete e; return nullptr; }
    return e;
}

int32_t ir_enc_encode(void* h, int32_t slot, uint64_t frameIdx, int32_t forceKey) {
    auto* e = static_cast<Encoder*>(h);
    if (slot < 0 || (size_t)slot >= e->pool.size()) {
        e->lastError = "slot " + std::to_string(slot) + " out of range (pool " + std::to_string(e->pool.size()) + ")";
        return 0;
    }
    try { return e->encode(slot, frameIdx, forceKey != 0) ? 1 : 0; } catch (...) { e->lastError = "exception during encode"; return 0; }
}

void ir_enc_flush(void* h) {
    try { static_cast<Encoder*>(h)->flush(); } catch (...) {}
}

int32_t ir_enc_last_error(void* h, char* buf, int32_t len) {
    auto* e = static_cast<Encoder*>(h);
    setErr(buf, len, "%s", e->lastError.c_str());
    return (int32_t)e->lastError.size();
}

void ir_enc_destroy(void* h) {
    try { delete static_cast<Encoder*>(h); } catch (...) {}
}

// ---- GameInput ----
struct IrPadState {
    uint32_t connected;     // number of devices
    uint32_t buttons;       // IR_* bits, merged over all devices
    float lx, ly;           // left stick, -1..1 (y up), strongest device
    float lt, rt;           // triggers 0..1
};

int32_t ir_pad_init() {
    std::lock_guard<std::mutex> l(g_pad.mu);
    if (g_pad.gi) return 1;
    IGameInput* gi = nullptr;
    HRESULT hr = E_FAIL;
    // Loaded at run time so the app still starts where GameInput is missing (controller support is then off).
    HMODULE lib = LoadLibraryExW(L"GameInput.dll", nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (!lib) return 0;
    using CreateFn = HRESULT(WINAPI*)(IGameInput**);
    auto create = (CreateFn)GetProcAddress(lib, "GameInputCreate");
    if (!create) return 0;
    try { hr = create(&gi); } catch (...) { return 0; }
    if (FAILED(hr) || !gi) return 0;
    g_pad.gi = gi;
    return 1;
}

// Registered after init without holding the lock (the device callback takes it). `wake` (an event) is signalled
// on input changes. Returns 2 when input changes are signalled, 1 when the caller has to poll, 0 on failure.
int32_t ir_pad_start(HANDLE wake) {
    IGameInput* gi;
    { std::lock_guard<std::mutex> l(g_pad.mu); gi = g_pad.gi; }
    if (!gi) return 0;
    g_pad.wake.store(wake);
    gi->RegisterDeviceCallback(nullptr, GameInputKindController | GameInputKindGamepad, GameInputDeviceConnected,
                               GameInputBlockingEnumeration, nullptr, padDeviceCb, &g_pad.devTok);
    gi->RegisterSystemButtonCallback(nullptr, GameInputSystemButtonGuide | GameInputSystemButtonShare, nullptr, padSystemCb, &g_pad.sysTok);
    // Some GameInput versions don't implement reading callbacks on PC: then the caller polls.
    GameInputCallbackToken t = 0;
    HRESULT hr = E_FAIL;
    if (wake) hr = gi->RegisterReadingCallback(nullptr, GameInputKindController | GameInputKindGamepad, 0.0f, nullptr, padReadingCb, &t);
    if (FAILED(hr) || !t) return 1;
    { std::lock_guard<std::mutex> l(g_pad.mu); g_pad.readTok = t; }
    return 2;
}

int32_t ir_pad_poll(IrPadState* out) {
    std::memset(out, 0, sizeof(*out));
    std::lock_guard<std::mutex> l(g_pad.mu);
    if (!g_pad.gi) return 0;
    const uint32_t sys = g_pad.system.load();
    if (sys & 1) out->buttons |= IR_GUIDE;
    if (sys & 2) out->buttons |= IR_SHARE;
    out->connected = (uint32_t)g_pad.devices.size();
    float best = 0;
    for (IGameInputDevice* d : g_pad.devices) {
        IGameInputReading* r = nullptr;
        if (FAILED(g_pad.gi->GetCurrentReading(GameInputKindController | GameInputKindGamepad, d, &r)) || !r) continue;
        const DevState s = readDevice(d, r);
        r->Release();
        out->buttons |= s.buttons;
        const float m = s.lx * s.lx + s.ly * s.ly;
        if (m >= best) { best = m; out->lx = s.lx; out->ly = s.ly; }
        if (s.lt > out->lt) out->lt = s.lt;
        if (s.rt > out->rt) out->rt = s.rt;
    }
    return 1;
}

void ir_pad_rumble(float low, float high) {
    std::lock_guard<std::mutex> l(g_pad.mu);
    GameInputRumbleParams p{};
    p.lowFrequency = low;
    p.highFrequency = high;
    for (IGameInputDevice* d : g_pad.devices) d->SetRumbleState(&p);
}

void ir_pad_shutdown() {
    IGameInput* gi;
    GameInputCallbackToken a, b, c;
    {
        std::lock_guard<std::mutex> l(g_pad.mu);
        gi = g_pad.gi;
        a = g_pad.devTok;
        b = g_pad.sysTok;
        c = g_pad.readTok;
        g_pad.devTok = g_pad.sysTok = g_pad.readTok = 0;
    }
    if (!gi) return;
    if (c) gi->UnregisterCallback(c, 1000000);
    if (b) gi->UnregisterCallback(b, 1000000);
    if (a) gi->UnregisterCallback(a, 1000000);
    g_pad.wake.store(nullptr);
    std::lock_guard<std::mutex> l(g_pad.mu);
    for (auto* d : g_pad.devices) d->Release();
    g_pad.devices.clear();
    gi->Release();
    g_pad.gi = nullptr;
}

}  // extern "C"

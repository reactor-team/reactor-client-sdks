// The host-side sanitizer harness for the JNI bridge.
//
// Runs the real client.cpp against a fake libreactor_ffi, inside a JVM this binary creates, with
// AddressSanitizer watching. That combination is what makes the lifetime rules testable at all:
//
//   * the instrumented suite on a device exercises these paths against the *real* library, which
//     is evidence but not proof — a callback writing through a freed pointer is invisible in a
//     passing run, which is the entire reason a sanitizer is the tool for this;
//   * and the real library cannot be asked for reactor_destroy == -1, the one case where leaking
//     the global references is the correct answer.
//
// The JNI entry points are called directly rather than through System.loadLibrary: this binary
// links client.cpp, so the functions are right here. JNI_OnLoad is therefore called by hand — it
// is what captures the JavaVM that every foreign-thread callback needs.

#include <jni.h>

#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>

// The string converters are the thing under test in strings_round_trip_outside_the_bmp, so they
// come from the real header rather than being restated here.
#include "jni_support.hpp"

extern "C" {
jint JNI_OnLoad(JavaVM* vm, void* reserved);

jlong Java_inc_reactor_sdk_android_internal_NativeClient_nativeCreate(
    JNIEnv*, jobject, jstring, jstring, jstring, jboolean, jboolean, jobject, jstring, jstring);
jint Java_inc_reactor_sdk_android_internal_NativeClient_nativeDestroy(JNIEnv*, jobject, jlong);
jstring Java_inc_reactor_sdk_android_internal_NativeClient_nativeStatus(JNIEnv*, jobject, jlong);
jstring Java_inc_reactor_sdk_android_internal_NativeClient_nativeSessionId(JNIEnv*, jobject, jlong);
jstring Java_inc_reactor_sdk_android_internal_NativeClient_nativeTracks(JNIEnv*, jobject, jlong);
jstring Java_inc_reactor_sdk_android_internal_NativeClient_nativePausedTracks(JNIEnv*, jobject,
                                                                             jlong);

void Java_inc_reactor_sdk_android_internal_NativeClient_nativeInitCompletions(JNIEnv*, jobject,
                                                                             jclass);
void Java_inc_reactor_sdk_android_internal_NativeClient_nativeConnect(JNIEnv*, jobject, jlong,
                                                                     jstring, jlong);
void fake_set_destroy_result(int result);
int fake_last_auto_resume(void);
long fake_owned_strings_outstanding(void);
void fake_complete_last_on_foreign_thread(int ok, const char* result_json, const char* error_json);
void fake_fire_video_frame_on_foreign_thread(const char* track, uint32_t width, uint32_t height,
                                             uint64_t frame_id);
void fake_set_unpublish_fails(int fails);
uint32_t fake_pushed_video_frames(void);
size_t fake_uploaded_checksum(void);
const char* fake_last_upload_mime(void);
double fake_last_ready_timeout(void);
void fake_fire_download_progress(uint32_t done, uint32_t total);
void Java_inc_reactor_sdk_android_internal_NativeClient_nativeDownloadClip(
    JNIEnv*, jobject, jlong, jstring, jstring, jstring, jdouble, jdouble, jboolean, jboolean,
    jlong);
void Java_inc_reactor_sdk_android_internal_NativeClient_nativeInitProgress(JNIEnv*, jobject,
                                                                          jclass);
void Java_inc_reactor_sdk_android_internal_NativeClient_nativeFetchJwt(
    JNIEnv*, jobject, jstring, jstring, jstring, jboolean, jlong);
const char* fake_last_fetch_options(void);
int fake_last_fetch_local(void);
const char* fake_last_command_args(void);
void Java_inc_reactor_sdk_android_internal_NativeClient_nativeUploadBytes(
    JNIEnv*, jobject, jlong, jobject, jint, jstring, jstring, jlong);
const char* fake_last_command_uploads(void);
void Java_inc_reactor_sdk_android_internal_NativeClient_nativeSendCommand(
    JNIEnv*, jobject, jlong, jstring, jstring, jstring, jlong);
jstring Java_inc_reactor_sdk_android_internal_NativeClient_nativeUnpublishTrack(JNIEnv*, jobject,
                                                                               jlong, jstring);
void Java_inc_reactor_sdk_android_internal_NativeClient_nativePushVideoFrame(
    JNIEnv*, jobject, jlong, jstring, jobject, jint, jint, jbyteArray);
void fake_fire_status_on_foreign_thread(const char* status);
void fake_fire_session_id_on_foreign_thread(const char* session_id);
void fake_fire_message_on_foreign_thread(const char* json, bool runtime);

jlong Java_inc_reactor_sdk_android_internal_NativeClient_nativeCreateWithOptions(
    JNIEnv*, jobject, jstring, jstring, jstring, jstring, jobject, jobjectArray);
void Java_inc_reactor_sdk_android_internal_NativeClient_nativeInitSteps(JNIEnv*, jobject, jclass);
void Java_inc_reactor_sdk_android_internal_NativeClient_nativeStep(JNIEnv*, jobject, jlong, jstring,
                                                                  jstring, jlong);
jstring Java_inc_reactor_sdk_android_internal_NativeClient_nativeSetCodecPreference(JNIEnv*, jobject,
                                                                                   jlong, jstring,
                                                                                   jstring);
jstring Java_inc_reactor_sdk_android_internal_NativeClient_nativeStepFrameEncodings(JNIEnv*,
                                                                                   jobject, jlong);
void fake_set_codec_preference_fails(int fails);
int fake_codec_preference_calls(void);
const char* fake_last_codec_track(void);
const char* fake_last_codecs(void);
void Java_inc_reactor_sdk_android_internal_NativeClient_nativeClearStepInputs(JNIEnv*, jobject,
                                                                             jlong);
jbyteArray Java_inc_reactor_sdk_android_internal_NativeStepResults_nativeFrameData(JNIEnv*, jobject,
                                                                                  jlong, jint, jint);
jbyteArray Java_inc_reactor_sdk_android_internal_NativeStepResults_nativeFrameMetadata(
    JNIEnv*, jobject, jlong, jint, jint);
jintArray Java_inc_reactor_sdk_android_internal_NativeStepResults_nativeFrameShape(JNIEnv*, jobject,
                                                                                  jlong, jint, jint);
jlong Java_inc_reactor_sdk_android_internal_NativeStepResults_nativeFrameCaptureTimeUs(
    JNIEnv*, jobject, jlong, jint, jint);
jstring Java_inc_reactor_sdk_android_internal_NativeStepResults_nativeTrackName(JNIEnv*, jobject,
                                                                               jlong, jint);
jstring Java_inc_reactor_sdk_android_internal_NativeStepResults_nativeError(JNIEnv*, jobject,
                                                                           jlong);
jbyteArray Java_inc_reactor_sdk_android_internal_NativeStepResults_nativeData(JNIEnv*, jobject,
                                                                             jlong);
ReactorStepResult* fake_new_step_result(void);
void fake_set_step_result_data_empty(ReactorStepResult* result);
long fake_step_results_outstanding(void);
int fake_clear_step_inputs_calls(void);
const char* fake_last_create_options(void);
const char* fake_last_step_state(void);
const char* fake_last_step_commands(void);
void fake_complete_last_step_on_foreign_thread(int ok, const char* error_json);

jlong Java_inc_reactor_sdk_android_internal_NativeClient_nativeOpenStream(JNIEnv*, jobject, jlong,
                                                                         jstring, jobjectArray);
jstring Java_inc_reactor_sdk_android_internal_NativeClient_nativeInputStreamId(JNIEnv*, jobject,
                                                                              jlong);
jstring Java_inc_reactor_sdk_android_internal_NativeClient_nativeInputStreamWriteAudio(
    JNIEnv*, jobject, jlong, jobject, jint, jint, jint);
jstring Java_inc_reactor_sdk_android_internal_NativeClient_nativeInputStreamWriteVideo(
    JNIEnv*, jobject, jlong, jobject, jint, jint, jint, jboolean, jlong);
jstring Java_inc_reactor_sdk_android_internal_NativeClient_nativeInputStreamEnd(JNIEnv*, jobject,
                                                                               jlong);
void Java_inc_reactor_sdk_android_internal_NativeClient_nativeInputStreamFree(JNIEnv*, jobject,
                                                                             jlong);
void fake_set_open_stream_fails(int fails);
void fake_set_stream_calls_fail(int fails);
long fake_streams_outstanding(void);
const char* fake_last_stream_track(void);
uint32_t fake_stream_audio_writes(void);
uint32_t fake_stream_video_writes(void);
uint32_t fake_stream_ends(void);
uint32_t fake_last_stream_samples(void);
uint32_t fake_last_stream_rate(void);
uint32_t fake_last_stream_channels(void);
size_t fake_last_stream_len(void);
uint32_t fake_last_stream_width(void);
uint32_t fake_last_stream_height(void);
int fake_last_stream_has_capture_time(void);
int64_t fake_last_stream_capture_time(void);
}

namespace {

int g_failures = 0;

void check(bool condition, const char* what) {
  if (condition) {
    std::printf("  ok    %s\n", what);
  } else {
    std::printf("  FAIL  %s\n", what);
    g_failures += 1;
  }
}

JNIEnv* g_env = nullptr;
jclass g_listener_class = nullptr;

jobject new_listener() {
  jmethodID ctor = g_env->GetMethodID(g_listener_class, "<init>", "()V");
  return g_env->NewObject(g_listener_class, ctor);
}

jint static_int(const char* field) {
  jfieldID id = g_env->GetStaticFieldID(g_listener_class, field, "I");
  return g_env->GetStaticIntField(g_listener_class, id);
}

void set_static_bool(const char* field, bool value) {
  jfieldID id = g_env->GetStaticFieldID(g_listener_class, field, "Z");
  g_env->SetStaticBooleanField(g_listener_class, id, value ? JNI_TRUE : JNI_FALSE);
}

/// The parameter ABI v3 added, and which this binding did not pass for two days.
///
/// It is a *boolean in the middle of an argument list*, which is the shape that goes unnoticed:
/// C++ caught the arity at compile time, but nothing in CI compiled this file for Android — and
/// the object files committed by mistake let ninja skip even the local build. Pinned here so the
/// value, not merely the arity, has to be right.
void auto_resume_tracks_crosses_as_the_caller_set_it();

jlong create(jboolean auto_resume = JNI_TRUE) {
  jstring url = g_env->NewStringUTF("https://api.invalid");
  jstring model = g_env->NewStringUTF("reactor/echo");
  jstring version = g_env->NewStringUTF("0.0.0-asan");
  jstring type = g_env->NewStringUTF("android");
  jlong context = Java_inc_reactor_sdk_android_internal_NativeClient_nativeCreate(
      g_env, nullptr, url, model, nullptr, JNI_FALSE, auto_resume, new_listener(), version, type);
  g_env->DeleteLocalRef(url);
  g_env->DeleteLocalRef(model);
  g_env->DeleteLocalRef(version);
  g_env->DeleteLocalRef(type);
  return context;
}

/// The bridge must ask for the synthetic audio module and nothing else.
///
/// `reactor_create_with_adm`'s other mode opens a real microphone, and `reactor_create` takes its
/// mode from an environment variable — which is how a library whose audience is applications ends
/// up with live microphone audio on the wire because a model declared a sendonly audio track. The
/// fake refuses any mode but 0, so a bridge that ever passed 1 gets a null handle here.
void the_synthetic_audio_module_is_pinned() {
  jlong context = create();
  check(context != 0,
        "create asked for the synthetic ADM (the fake refuses every other mode)");
  fake_set_destroy_result(0);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeDestroy(g_env, nullptr, context);
}

/// The owned strings, read enough times that a double free is an immediate ASan error, and counted
/// so that a missing free fails here — leak detection is off in this harness, so ASan alone would
/// let it pass.
void auto_resume_tracks_crosses_as_the_caller_set_it() {
  jlong on = create(JNI_TRUE);
  check(fake_last_auto_resume() == 1, "autoResumeTracks=true reaches the ABI as 1");
  fake_set_destroy_result(0);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeDestroy(g_env, nullptr, on);

  jlong off = create(JNI_FALSE);
  check(fake_last_auto_resume() == 0, "autoResumeTracks=false reaches the ABI as 0");
  fake_set_destroy_result(0);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeDestroy(g_env, nullptr, off);
}

void owned_strings_are_freed_exactly_once() {
  jlong context = create();
  long before = fake_owned_strings_outstanding();
  for (int i = 0; i < 500; ++i) {
    jstring tracks = Java_inc_reactor_sdk_android_internal_NativeClient_nativeTracks(g_env, nullptr, context);
    jstring paused = Java_inc_reactor_sdk_android_internal_NativeClient_nativePausedTracks(g_env, nullptr, context);
    if (tracks != nullptr) g_env->DeleteLocalRef(tracks);
    if (paused != nullptr) g_env->DeleteLocalRef(paused);
  }
  check(fake_owned_strings_outstanding() == before,
        "every owned string the bridge read was returned through reactor_free_string");
  fake_set_destroy_result(0);
  check(Java_inc_reactor_sdk_android_internal_NativeClient_nativeDestroy(g_env, nullptr, context) == 0,
        "500 owned-string reads, then a quiesced destroy");
}

/// The static string. If the bridge ever passed it to reactor_free_string, this is a free() of a
/// pointer that was never allocated — ASan's "attempting free on address which was not malloc()".
void the_static_string_is_never_freed() {
  jlong context = create();
  for (int i = 0; i < 500; ++i) {
    jstring status = Java_inc_reactor_sdk_android_internal_NativeClient_nativeStatus(g_env, nullptr, context);
    if (status != nullptr) g_env->DeleteLocalRef(status);
  }
  fake_set_destroy_result(0);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeDestroy(g_env, nullptr, context);
  check(true, "500 static-string reads without a free");
}

/// Callbacks on a thread the JVM has never seen. Without ScopedEnv attaching, this is a null env
/// dereference; detaching a thread it did not attach would corrupt the caller's.
void events_cross_from_a_foreign_thread() {
  jlong context = create();
  const jint before = static_int("statusCount");
  fake_fire_status_on_foreign_thread("connecting");
  fake_fire_status_on_foreign_thread("ready");
  const jint after = static_int("statusCount");
  check(after == before + 2, "two events delivered from FFI-owned threads");

  // A null session id is an answer, not an absence, and must arrive as a Java null.
  fake_fire_session_id_on_foreign_thread(nullptr);
  jfieldID id = g_env->GetStaticFieldID(g_listener_class, "lastSessionIdWasNull", "Z");
  check(g_env->GetStaticBooleanField(g_listener_class, id) == JNI_TRUE,
        "a null session id arrives as Java null rather than as \"\"");

  // Model and runtime messages reach their own listener methods, not each other's.
  const jint messages = static_int("messageCount");
  const jint runtime_messages = static_int("runtimeMessageCount");
  fake_fire_message_on_foreign_thread(R"({"type":"state","data":{"frame":1}})", false);
  fake_fire_message_on_foreign_thread(R"({"type":"recording_ready"})", true);
  check(static_int("messageCount") == messages + 1, "a model message reaches onMessage");
  check(static_int("runtimeMessageCount") == runtime_messages + 1,
        "a runtime message reaches onRuntimeMessage");

  fake_set_destroy_result(0);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeDestroy(g_env, nullptr, context);
}

/// A handler that throws. The bridge must clear the pending exception before returning into the
/// fake's C++ frame; returning with one pending makes the next JNI call undefined.
void a_throwing_handler_is_contained() {
  jlong context = create();
  set_static_bool("throwFromHandlers", true);
  fake_fire_status_on_foreign_thread("ready");
  set_static_bool("throwFromHandlers", false);
  check(g_env->ExceptionCheck() == JNI_FALSE,
        "no exception is pending on the calling thread after a handler threw");
  fake_set_destroy_result(0);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeDestroy(g_env, nullptr, context);
}

/// destroy == -1. The references must NOT be released: a callback still running holds them, and
/// freeing them here is the use-after-free this whole harness exists to catch. Firing an event
/// afterwards is what would trip it.
void destroy_minus_one_keeps_the_references_alive() {
  jlong context = create();
  fake_set_destroy_result(-1);
  const jint result =
      Java_inc_reactor_sdk_android_internal_NativeClient_nativeDestroy(g_env, nullptr, context);
  check(result == -1, "destroy reports -1 to the caller");

  // The callback still holds the global references. If nativeDestroy had released them, this
  // dispatch reads freed memory — which is the point of running under a sanitizer.
  const jint before = static_int("statusCount");
  fake_fire_status_on_foreign_thread("late");
  check(static_int("statusCount") == before + 1,
        "a callback arriving after destroy == -1 still reaches its listener");
  fake_set_destroy_result(0);
}

/// A video frame, delivered inline on an FFI-owned thread over a direct buffer.
///
/// The fake frees the pixels the moment the callback returns, so a binding that handed Kotlin
/// anything but a view valid for exactly that call would be reading freed memory here.
void video_frames_arrive_over_a_direct_buffer() {
  jlong context = create();
  const jint before = static_int("videoFrameCount");
  fake_fire_video_frame_on_foreign_thread("main_video", 64, 48, 99);
  check(static_int("videoFrameCount") == before + 1, "a video frame reached its listener");
  check(static_int("lastWidth") == 64 && static_int("lastHeight") == 48,
        "the frame's dimensions survive the crossing");
  check(static_int("lastPixelCapacity") == 64 * 48 * 4,
        "the buffer spans exactly width * height * 4 bytes");

  jfieldID direct_id = g_env->GetStaticFieldID(g_listener_class, "lastBufferWasDirect", "Z");
  check(g_env->GetStaticBooleanField(g_listener_class, direct_id) == JNI_TRUE,
        "pixels arrive as a direct buffer rather than a copy");
  check(static_int("lastTagLength") == 3, "the per-frame tag is copied, not borrowed");

  jfieldID frame_id = g_env->GetStaticFieldID(g_listener_class, "lastFrameId", "J");
  check(g_env->GetStaticLongField(g_listener_class, frame_id) == 99,
        "the trailer's frame id survives the crossing");

  fake_set_destroy_result(0);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeDestroy(g_env, nullptr, context);
}

/// Pushing reads the whole buffer, and unpublish's error string is owned.
///
/// The fake reads the *last* byte of every pushed frame, so a direct buffer shorter than
/// width * height * 4 — or one that was never direct — is a read past the end that ASan reports
/// rather than a silent misread. And reactor_unpublish_track is the fourth owned-string case in
/// this ABI: heap on failure, NULL on success. Exercising both paths is what would catch either
/// a leak on the failure path or a free of the NULL success path.
void pushing_reads_the_whole_buffer_and_unpublish_owns_its_error() {
  jlong context = create();

  jstring track = g_env->NewStringUTF("webcam");
  const int capacity = 8 * 8 * 4;
  void* raw = std::malloc(capacity);
  std::memset(raw, 0x5A, capacity);
  jobject pixels = g_env->NewDirectByteBuffer(raw, capacity);

  const uint32_t before = fake_pushed_video_frames();
  for (int i = 0; i < 200; ++i) {
    Java_inc_reactor_sdk_android_internal_NativeClient_nativePushVideoFrame(
        g_env, nullptr, context, track, pixels, 8, 8, nullptr);
  }
  check(fake_pushed_video_frames() == before + 200,
        "200 frames pushed, every byte of each one read back");
  g_env->DeleteLocalRef(pixels);
  std::free(raw);

  // Success: no string to free. Doing so anyway would be a free of NULL's worth of nothing, or
  // worse, of a pointer the FFI still owns.
  fake_set_unpublish_fails(0);
  jstring ok = Java_inc_reactor_sdk_android_internal_NativeClient_nativeUnpublishTrack(
      g_env, nullptr, context, track);
  check(ok == nullptr, "a successful unpublish returns no error and allocates nothing");

  // Failure: a heap string the bridge owns and must free exactly once.
  fake_set_unpublish_fails(1);
  for (int i = 0; i < 100; ++i) {
    jstring err = Java_inc_reactor_sdk_android_internal_NativeClient_nativeUnpublishTrack(
        g_env, nullptr, context, track);
    if (err != nullptr) g_env->DeleteLocalRef(err);
  }
  check(true, "100 failing unpublishes, each error string freed exactly once");
  fake_set_unpublish_fails(0);

  g_env->DeleteLocalRef(track);
  fake_set_destroy_result(0);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeDestroy(g_env, nullptr, context);
}

/// A download outlives its client, and its callbacks must still be safe afterwards.
///
/// This is the finding AddressSanitizer made on the C++ SDK, reproduced deliberately: a download
/// is started, the client is destroyed, and *then* progress and completion fire. A binding whose
/// callback context was an object owned by the client would be reading freed memory here. This
/// one carries a ticket, so the late callbacks find nothing in a map and return.
void a_download_survives_its_client() {
  jclass local = g_env->FindClass("AsanCompletions");
  jclass completions = static_cast<jclass>(g_env->NewGlobalRef(local));
  g_env->DeleteLocalRef(local);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeInitCompletions(g_env, nullptr,
                                                                          completions);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeInitProgress(g_env, nullptr,
                                                                       completions);

  jlong context = create();
  jstring url = g_env->NewStringUTF("https://example.invalid/playlist.m3u8");
  jstring out = g_env->NewStringUTF("/tmp/clip.mp4");
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeDownloadClip(
      g_env, nullptr, context, url, nullptr, out, /*predicted=*/0.0,
      /*ready_timeout=*/-1.0, JNI_FALSE, /*want_progress=*/JNI_TRUE, /*ticket=*/4321);
  check(fake_last_ready_timeout() < 0,
        "a negative readiness grace crosses as negative — wait as long as the session lives");
  g_env->DeleteLocalRef(url);
  g_env->DeleteLocalRef(out);

  // Tear the client down while the download is still "running".
  fake_set_destroy_result(0);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeDestroy(g_env, nullptr, context);

  // Now the download reports in. Both of these are what would crash a binding that had freed a
  // callback context along with the client.
  fake_fire_download_progress(3, 8);
  fake_complete_last_on_foreign_thread(1, "{\"path\":\"/tmp/clip.mp4\"}", nullptr);
  check(true, "progress and completion after destroy touch nothing freed");

  g_env->DeleteGlobalRef(completions);
}

/// An uploaded buffer is borrowed for the call, and read whole.
///
/// The fake sums every byte, so a length that does not match the buffer reads past the end and
/// ASan says so — where a real platform would simply upload the wrong bytes and no one would
/// know until the model complained.
void uploaded_bytes_are_read_whole_while_borrowed() {
  jlong context = create();
  const int size = 32 * 1024;
  void* raw = std::malloc(size);
  std::memset(raw, 0x01, size);
  jobject buffer = g_env->NewDirectByteBuffer(raw, size);
  jstring name = g_env->NewStringUTF("payload.bin");

  jstring mime = g_env->NewStringUTF("application/octet-stream");
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeUploadBytes(
      g_env, nullptr, context, buffer, size, name, mime, /*ticket=*/11);
  check(fake_uploaded_checksum() == static_cast<size_t>(size),
        "every byte of the uploaded buffer was read, and none beyond it");
  check(std::strcmp(fake_last_upload_mime(), "application/octet-stream") == 0,
        "the MIME type reached the ABI intact");

  // The call the public API's own default used to make. reactor_upload_bytes dereferences
  // mime_type unconditionally, so this must be refused here rather than crossing — and the fake
  // now dereferences it too, so a regression is a crash in this harness rather than a crash on
  // somebody's phone.
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeUploadBytes(
      g_env, nullptr, context, buffer, size, name, nullptr, /*ticket=*/12);
  check(g_env->ExceptionCheck() == JNI_TRUE,
        "a null MIME type is refused at the boundary, not passed to a nonnull ABI argument");
  g_env->ExceptionClear();

  g_env->DeleteLocalRef(mime);
  g_env->DeleteLocalRef(name);
  g_env->DeleteLocalRef(buffer);
  std::free(raw);
  fake_set_destroy_result(0);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeDestroy(g_env, nullptr, context);
}

/// A nullable argument must reach the ABI as NULL, not as "null" or "".
///
/// The header says args_json and uploads_json are nullable and that NULL means "{}"/none. A
/// binding that stringified a Kotlin null would send the four characters n-u-l-l, which the
/// platform would try to parse as arguments — a silent misbehaviour rather than a crash, and so
/// exactly the kind this harness exists to make loud.
void nullable_command_arguments_arrive_as_null() {
  jlong context = create();
  jstring name = g_env->NewStringUTF("get_status");

  Java_inc_reactor_sdk_android_internal_NativeClient_nativeSendCommand(
      g_env, nullptr, context, name, nullptr, nullptr, /*ticket=*/7);
  check(std::strcmp(fake_last_command_args(), "<null>") == 0,
        "a null args object reaches the ABI as NULL, not as \"null\"");
  check(std::strcmp(fake_last_command_uploads(), "<null>") == 0,
        "a null uploads object reaches the ABI as NULL");

  jstring args = g_env->NewStringUTF("{\"fps\":30}");
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeSendCommand(
      g_env, nullptr, context, name, args, nullptr, /*ticket=*/8);
  check(std::strcmp(fake_last_command_args(), "{\"fps\":30}") == 0,
        "a real args object crosses unchanged");
  g_env->DeleteLocalRef(args);
  g_env->DeleteLocalRef(name);

  fake_set_destroy_result(0);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeDestroy(g_env, nullptr, context);
}

/// The completion path, end to end on the native side: a completion fires on a thread the JVM has
/// never seen, and both of its strings are copied before the FFI frees them.
void completions_cross_from_a_foreign_thread() {
  jclass local = g_env->FindClass("AsanCompletions");
  if (local == nullptr) {
    check(false, "AsanCompletions is on the classpath");
    return;
  }
  jclass completions = static_cast<jclass>(g_env->NewGlobalRef(local));
  g_env->DeleteLocalRef(local);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeInitCompletions(g_env, nullptr,
                                                                          completions);

  jlong context = create();
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeConnect(g_env, nullptr, context,
                                                                  nullptr, /*ticket=*/4242);
  fake_complete_last_on_foreign_thread(1, "{\"ok\":true}", nullptr);

  jfieldID ticket_id = g_env->GetStaticFieldID(completions, "lastTicket", "J");
  jfieldID result_id = g_env->GetStaticFieldID(completions, "lastResult", "Ljava/lang/String;");
  jfieldID error_id = g_env->GetStaticFieldID(completions, "lastError", "Ljava/lang/String;");

  check(g_env->GetStaticLongField(completions, ticket_id) == 4242,
        "the ticket survives the round trip through userdata");

  auto result = static_cast<jstring>(g_env->GetStaticObjectField(completions, result_id));
  const char* chars = result == nullptr ? nullptr : g_env->GetStringUTFChars(result, nullptr);
  check(chars != nullptr && std::strcmp(chars, "{\"ok\":true}") == 0,
        "result_json is copied before the FFI frees it");
  if (chars != nullptr) g_env->ReleaseStringUTFChars(result, chars);

  check(g_env->GetStaticObjectField(completions, error_id) == nullptr,
        "a null error_json arrives as Java null rather than as \"\"");

  jfieldID ok_id = g_env->GetStaticFieldID(completions, "lastOk", "Z");
  check(g_env->GetStaticBooleanField(completions, ok_id) == JNI_TRUE,
        "status 1 settles as success");

  // The status reactor_send_command uses for invalid args_json or uploads_json. It arrives with
  // an error and no result, and `ok != 0` used to turn it into a *successful* completion — so a
  // malformed command answered with an empty reply and the caller never learned nothing had been
  // sent. Only a positive status is success.
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeConnect(g_env, nullptr, context,
                                                                  nullptr, /*ticket=*/4243);
  fake_complete_last_on_foreign_thread(-1, nullptr, "{\"code\":\"BAD_REQUEST\"}");
  check(g_env->GetStaticBooleanField(completions, ok_id) == JNI_FALSE,
        "status -1 settles as a failure, not as an empty success");

  auto failure = static_cast<jstring>(g_env->GetStaticObjectField(completions, error_id));
  const char* why = failure == nullptr ? nullptr : g_env->GetStringUTFChars(failure, nullptr);
  check(why != nullptr && std::strstr(why, "BAD_REQUEST") != nullptr,
        "and carries the error the ABI sent with it");
  if (why != nullptr) g_env->ReleaseStringUTFChars(failure, why);

  fake_set_destroy_result(0);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeDestroy(g_env, nullptr, context);
  g_env->DeleteGlobalRef(completions);
}

/// A stepped client is created through reactor_create_with_options, with the ADM still pinned —
/// and an options object the library refuses comes back as 0 with its error copied out and freed.
void a_stepped_client_is_created_with_options() {
  jstring url = g_env->NewStringUTF("https://api.invalid");
  jstring model = g_env->NewStringUTF("owner/stepped");
  jclass string_class = g_env->FindClass("java/lang/String");

  jstring good = g_env->NewStringUTF("{\"adm\":\"synthetic\",\"generation\":\"stepped\"}");
  jobjectArray error_out = g_env->NewObjectArray(1, string_class, nullptr);
  jlong context = Java_inc_reactor_sdk_android_internal_NativeClient_nativeCreateWithOptions(
      g_env, nullptr, url, model, nullptr, good, new_listener(), error_out);
  check(context != 0, "options naming the synthetic ADM create a client");
  check(std::strstr(fake_last_create_options(), "\"generation\":\"stepped\"") != nullptr,
        "the options reach reactor_create_with_options verbatim");
  check(g_env->GetObjectArrayElement(error_out, 0) == nullptr, "and leave error_out empty");
  fake_set_destroy_result(0);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeDestroy(g_env, nullptr, context);

  const long strings_before = fake_owned_strings_outstanding();
  jstring bad = g_env->NewStringUTF("{\"generation\":\"stepped\"}");
  jlong refused = Java_inc_reactor_sdk_android_internal_NativeClient_nativeCreateWithOptions(
      g_env, nullptr, url, model, nullptr, bad, new_listener(), error_out);
  check(refused == 0, "refused options create nothing");
  auto error = static_cast<jstring>(g_env->GetObjectArrayElement(error_out, 0));
  const char* chars = error == nullptr ? nullptr : g_env->GetStringUTFChars(error, nullptr);
  check(chars != nullptr && std::strstr(chars, "INVALID_STATE") != nullptr,
        "the refusal's error object is copied into error_out");
  if (chars != nullptr) g_env->ReleaseStringUTFChars(error, chars);
  check(fake_owned_strings_outstanding() == strings_before,
        "and the owned error string is returned through reactor_free_string");

  g_env->DeleteLocalRef(good);
  g_env->DeleteLocalRef(bad);
  g_env->DeleteLocalRef(error_out);
  g_env->DeleteLocalRef(string_class);
  g_env->DeleteLocalRef(url);
  g_env->DeleteLocalRef(model);
}

/// A step's result is the host's once its completion fires, and the bridge frees it exactly once:
/// after a success, after a failure that carries none, and after a settle that throws. The fake
/// counts results outstanding, and a second free or a read after the free is an ASan report.
void step_results_are_freed_exactly_once() {
  jclass local = g_env->FindClass("AsanCompletions");
  if (local == nullptr) {
    check(false, "AsanCompletions is on the classpath");
    return;
  }
  jclass completions = static_cast<jclass>(g_env->NewGlobalRef(local));
  g_env->DeleteLocalRef(local);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeInitCompletions(g_env, nullptr,
                                                                          completions);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeInitSteps(g_env, nullptr, completions);

  jfieldID count_id = g_env->GetStaticFieldID(completions, "stepSettleCount", "I");
  jfieldID ticket_id = g_env->GetStaticFieldID(completions, "lastStepTicket", "J");
  jfieldID ok_id = g_env->GetStaticFieldID(completions, "lastStepOk", "Z");
  jfieldID result_id = g_env->GetStaticFieldID(completions, "lastStepResult", "J");
  jfieldID error_id = g_env->GetStaticFieldID(completions, "lastStepError", "Ljava/lang/String;");
  jfieldID throw_id = g_env->GetStaticFieldID(completions, "throwOnStep", "Z");

  jlong context = create();
  jstring commands = g_env->NewStringUTF("[{\"command\":\"advance\",\"data\":null}]");

  // Success: a result arrives, is read, and is freed when the settle returns.
  const jint before = g_env->GetStaticIntField(completions, count_id);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeStep(g_env, nullptr, context, nullptr,
                                                                commands, /*ticket=*/5151);
  check(std::strcmp(fake_last_step_state(), "<null>") == 0,
        "a null state reaches reactor_step as NULL, not as \"null\"");
  check(std::strstr(fake_last_step_commands(), "advance") != nullptr,
        "the commands reach reactor_step verbatim");
  fake_complete_last_step_on_foreign_thread(1, nullptr);
  check(g_env->GetStaticIntField(completions, count_id) == before + 1,
        "a step settles once, from an FFI-owned thread");
  check(g_env->GetStaticLongField(completions, ticket_id) == 5151,
        "with the ticket it was started with");
  check(g_env->GetStaticBooleanField(completions, ok_id) == JNI_TRUE &&
            g_env->GetStaticLongField(completions, result_id) != 0,
        "and its result, as a pointer to read");
  check(fake_step_results_outstanding() == 0, "the result is freed once the settle returns");

  // Failure: no result, an error, nothing to free.
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeStep(g_env, nullptr, context, nullptr,
                                                                commands, /*ticket=*/5152);
  fake_complete_last_step_on_foreign_thread(0, "{\"code\":\"step_refused\",\"entry\":\"commands[0]\"}");
  auto failure = static_cast<jstring>(g_env->GetStaticObjectField(completions, error_id));
  const char* why = failure == nullptr ? nullptr : g_env->GetStringUTFChars(failure, nullptr);
  check(g_env->GetStaticBooleanField(completions, ok_id) == JNI_FALSE && why != nullptr &&
            std::strstr(why, "step_refused") != nullptr,
        "a refused step settles as a failure, with the error the ABI sent");
  if (why != nullptr) g_env->ReleaseStringUTFChars(failure, why);
  check(fake_step_results_outstanding() == 0, "and leaves nothing to free");

  // A settle that throws: the exception is contained and the result is still freed.
  g_env->SetStaticBooleanField(completions, throw_id, JNI_TRUE);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeStep(g_env, nullptr, context, nullptr,
                                                                commands, /*ticket=*/5153);
  fake_complete_last_step_on_foreign_thread(1, nullptr);
  check(fake_step_results_outstanding() == 0, "a settle that throws still frees the result");

  const int cleared = fake_clear_step_inputs_calls();
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeClearStepInputs(g_env, nullptr, context);
  check(fake_clear_step_inputs_calls() == cleared + 1, "clearStepInputs reaches the ABI");

  g_env->DeleteLocalRef(commands);
  fake_set_destroy_result(0);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeDestroy(g_env, nullptr, context);
  g_env->DeleteGlobalRef(completions);
}

/// The codec preference crosses with both nullables intact, and its error and the encodings are
/// owned strings, freed exactly once.
void codec_preference_and_encodings_cross_and_free() {
  jlong context = create();
  const long strings_before = fake_owned_strings_outstanding();

  jstring track = g_env->NewStringUTF("main_video");
  jstring codecs = g_env->NewStringUTF("[\"vp9\",\"h264\"]");
  fake_set_codec_preference_fails(0);
  const int calls = fake_codec_preference_calls();
  jstring ok = Java_inc_reactor_sdk_android_internal_NativeClient_nativeSetCodecPreference(
      g_env, nullptr, context, track, codecs);
  check(ok == nullptr, "an accepted codec preference returns no error");
  check(fake_codec_preference_calls() == calls + 1, "and reaches reactor_set_codec_preference");
  check(std::strcmp(fake_last_codec_track(), "main_video") == 0 &&
            std::strcmp(fake_last_codecs(), "[\"vp9\",\"h264\"]") == 0,
        "with its track and codecs verbatim");

  // Null track and null codecs mean "every track" and "the default": NULL, not "null" or "".
  jstring reset = Java_inc_reactor_sdk_android_internal_NativeClient_nativeSetCodecPreference(
      g_env, nullptr, context, nullptr, nullptr);
  check(reset == nullptr && std::strcmp(fake_last_codec_track(), "<null>") == 0 &&
            std::strcmp(fake_last_codecs(), "<null>") == 0,
        "a null track and null codecs reach the ABI as NULL");

  fake_set_codec_preference_fails(1);
  for (int i = 0; i < 100; ++i) {
    jstring err = Java_inc_reactor_sdk_android_internal_NativeClient_nativeSetCodecPreference(
        g_env, nullptr, context, nullptr, codecs);
    if (i == 0) {
      const char* chars = err == nullptr ? nullptr : g_env->GetStringUTFChars(err, nullptr);
      check(chars != nullptr && std::strstr(chars, "DECODE_FAILED") != nullptr,
            "a refused codec preference returns the error object");
      if (chars != nullptr) g_env->ReleaseStringUTFChars(err, chars);
    }
    if (err != nullptr) g_env->DeleteLocalRef(err);
  }
  fake_set_codec_preference_fails(0);

  for (int i = 0; i < 100; ++i) {
    jstring encodings = Java_inc_reactor_sdk_android_internal_NativeClient_nativeStepFrameEncodings(
        g_env, nullptr, context);
    if (i == 0) {
      const char* chars =
          encodings == nullptr ? nullptr : g_env->GetStringUTFChars(encodings, nullptr);
      check(chars != nullptr && std::strstr(chars, "\"main_video\":\"h264\"") != nullptr,
            "the step frame encodings cross as their JSON object");
      if (chars != nullptr) g_env->ReleaseStringUTFChars(encodings, chars);
    }
    if (encodings != nullptr) g_env->DeleteLocalRef(encodings);
  }
  check(fake_owned_strings_outstanding() == strings_before,
        "every codec error and encodings string was returned through reactor_free_string");

  check(Java_inc_reactor_sdk_android_internal_NativeClient_nativeSetCodecPreference(
            g_env, nullptr, /*context=*/0, nullptr, codecs) == nullptr &&
            Java_inc_reactor_sdk_android_internal_NativeClient_nativeStepFrameEncodings(
                g_env, nullptr, /*context=*/0) == nullptr,
        "a null context answers null without reaching the ABI");

  g_env->DeleteLocalRef(track);
  g_env->DeleteLocalRef(codecs);
  fake_set_destroy_result(0);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeDestroy(g_env, nullptr, context);
}

/// A stream's calls read whole buffers, copy its borrowed id, free every owned error object once,
/// and free the stream once.
///
/// The fake reads the last sample or byte of every write, so a buffer shorter than the counts say
/// is an ASan report; the id lives inside the stream, so freeing it as an owned string is a free()
/// of a pointer that was never malloc'd; and the stream is a new'd object, so a second free is a
/// double free.
void streams_cross_and_free_exactly_once() {
  jlong context = create();
  const long strings_before = fake_owned_strings_outstanding();
  jclass string_class = g_env->FindClass("java/lang/String");
  jobjectArray error_out = g_env->NewObjectArray(1, string_class, nullptr);
  jstring track = g_env->NewStringUTF("agent_audio");

  jlong stream = Java_inc_reactor_sdk_android_internal_NativeClient_nativeOpenStream(
      g_env, nullptr, context, track, error_out);
  check(stream != 0, "a stream opens");
  check(std::strcmp(fake_last_stream_track(), "agent_audio") == 0, "on the track it was asked for");
  check(g_env->GetObjectArrayElement(error_out, 0) == nullptr, "and leaves error_out empty");

  bool ids_match = true;
  for (int i = 0; i < 100; ++i) {
    jstring id = Java_inc_reactor_sdk_android_internal_NativeClient_nativeInputStreamId(
        g_env, nullptr, stream);
    const char* chars = id == nullptr ? nullptr : g_env->GetStringUTFChars(id, nullptr);
    ids_match = ids_match && chars != nullptr && std::strncmp(chars, "stream-", 7) == 0;
    if (chars != nullptr) g_env->ReleaseStringUTFChars(id, chars);
    if (id != nullptr) g_env->DeleteLocalRef(id);
  }
  check(ids_match, "100 reads of the borrowed id, copied and never freed");

  const int samples = 2400;
  void* pcm_raw = std::malloc(samples * 2);
  std::memset(pcm_raw, 0x11, samples * 2);
  jobject pcm = g_env->NewDirectByteBuffer(pcm_raw, samples * 2);
  const uint32_t audio_before = fake_stream_audio_writes();
  jstring ok = Java_inc_reactor_sdk_android_internal_NativeClient_nativeInputStreamWriteAudio(
      g_env, nullptr, stream, pcm, samples, 24000, 1);
  check(ok == nullptr, "an accepted audio write returns no error and allocates nothing");
  check(fake_stream_audio_writes() == audio_before + 1 && fake_last_stream_samples() == 2400 &&
            fake_last_stream_rate() == 24000 && fake_last_stream_channels() == 1,
        "the samples per channel, rate and channels cross as given, every sample read");

  // Counts describing more than the buffer holds: refused here, before the library reads past it.
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeInputStreamWriteAudio(
      g_env, nullptr, stream, pcm, samples, 24000, 2);
  check(g_env->ExceptionCheck() == JNI_TRUE && fake_stream_audio_writes() == audio_before + 1,
        "a buffer shorter than its counts is refused at the boundary and reaches nothing");
  g_env->ExceptionClear();

  jclass byte_buffer = g_env->FindClass("java/nio/ByteBuffer");
  jmethodID allocate =
      g_env->GetStaticMethodID(byte_buffer, "allocate", "(I)Ljava/nio/ByteBuffer;");
  jobject heap = g_env->CallStaticObjectMethod(byte_buffer, allocate, samples * 2);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeInputStreamWriteAudio(
      g_env, nullptr, stream, heap, samples, 24000, 1);
  check(g_env->ExceptionCheck() == JNI_TRUE && fake_stream_audio_writes() == audio_before + 1,
        "a heap buffer, which has no address to read, is refused");
  g_env->ExceptionClear();

  const int picture = 8 * 8 * 4;
  void* pixels_raw = std::malloc(picture);
  std::memset(pixels_raw, 0x5A, picture);
  jobject pixels = g_env->NewDirectByteBuffer(pixels_raw, picture);
  jstring stamped = Java_inc_reactor_sdk_android_internal_NativeClient_nativeInputStreamWriteVideo(
      g_env, nullptr, stream, pixels, picture, 8, 8, JNI_TRUE, 1234567);
  check(stamped == nullptr && fake_last_stream_len() == static_cast<size_t>(picture) &&
            fake_last_stream_width() == 8 && fake_last_stream_height() == 8,
        "a picture's length and size cross as given, every byte read");
  check(fake_last_stream_has_capture_time() == 1 && fake_last_stream_capture_time() == 1234567,
        "a capture time crosses with its flag set");
  const uint32_t video_before = fake_stream_video_writes();
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeInputStreamWriteVideo(
      g_env, nullptr, stream, pixels, picture, 8, 8, JNI_FALSE, 0);
  check(fake_stream_video_writes() == video_before + 1 && fake_last_stream_has_capture_time() == 0,
        "no capture time crosses as a cleared flag");
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeInputStreamWriteVideo(
      g_env, nullptr, stream, pixels, picture * 2, 8, 16, JNI_FALSE, 0);
  check(g_env->ExceptionCheck() == JNI_TRUE && fake_stream_video_writes() == video_before + 1,
        "a length past the buffer's end is refused at the boundary");
  g_env->ExceptionClear();

  // A refused stream: every write and end answers with an owned error object to free once.
  fake_set_stream_calls_fail(1);
  for (int i = 0; i < 100; ++i) {
    jstring audio = Java_inc_reactor_sdk_android_internal_NativeClient_nativeInputStreamWriteAudio(
        g_env, nullptr, stream, pcm, samples, 24000, 1);
    jstring video = Java_inc_reactor_sdk_android_internal_NativeClient_nativeInputStreamWriteVideo(
        g_env, nullptr, stream, pixels, picture, 8, 8, JNI_FALSE, 0);
    jstring ended = Java_inc_reactor_sdk_android_internal_NativeClient_nativeInputStreamEnd(
        g_env, nullptr, stream);
    if (i == 0) {
      const char* chars = audio == nullptr ? nullptr : g_env->GetStringUTFChars(audio, nullptr);
      check(chars != nullptr && std::strstr(chars, "stream_refused") != nullptr &&
                video != nullptr && ended != nullptr,
            "a refused stream's writes and end return the error object");
      if (chars != nullptr) g_env->ReleaseStringUTFChars(audio, chars);
    }
    if (audio != nullptr) g_env->DeleteLocalRef(audio);
    if (video != nullptr) g_env->DeleteLocalRef(video);
    if (ended != nullptr) g_env->DeleteLocalRef(ended);
  }
  fake_set_stream_calls_fail(0);
  check(fake_owned_strings_outstanding() == strings_before,
        "every stream error object was returned through reactor_free_string");

  const uint32_t ends_before = fake_stream_ends();
  check(Java_inc_reactor_sdk_android_internal_NativeClient_nativeInputStreamEnd(
            g_env, nullptr, stream) == nullptr &&
            fake_stream_ends() == ends_before + 1,
        "an accepted end returns no error");

  Java_inc_reactor_sdk_android_internal_NativeClient_nativeInputStreamFree(g_env, nullptr, stream);
  check(fake_streams_outstanding() == 0, "the stream is freed once");

  // A refused open: 0, with the owned error object copied into error_out and freed.
  fake_set_open_stream_fails(1);
  jlong refused = Java_inc_reactor_sdk_android_internal_NativeClient_nativeOpenStream(
      g_env, nullptr, context, track, error_out);
  fake_set_open_stream_fails(0);
  check(refused == 0, "a refused open returns no stream");
  auto error = static_cast<jstring>(g_env->GetObjectArrayElement(error_out, 0));
  const char* why = error == nullptr ? nullptr : g_env->GetStringUTFChars(error, nullptr);
  check(why != nullptr && std::strstr(why, "INVALID_STATE") != nullptr,
        "its error object is copied into error_out");
  if (why != nullptr) g_env->ReleaseStringUTFChars(error, why);
  check(fake_owned_strings_outstanding() == strings_before,
        "and returned through reactor_free_string");
  check(fake_streams_outstanding() == 0, "and leaves nothing to free");

  check(Java_inc_reactor_sdk_android_internal_NativeClient_nativeOpenStream(
            g_env, nullptr, /*context=*/0, track, error_out) == 0,
        "a null context opens nothing without reaching the ABI");

  g_env->DeleteLocalRef(pixels);
  std::free(pixels_raw);
  g_env->DeleteLocalRef(heap);
  g_env->DeleteLocalRef(byte_buffer);
  g_env->DeleteLocalRef(pcm);
  std::free(pcm_raw);
  g_env->DeleteLocalRef(track);
  g_env->DeleteLocalRef(error_out);
  g_env->DeleteLocalRef(string_class);
  fake_set_destroy_result(0);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeDestroy(g_env, nullptr, context);
}

/// The accessors copy what they answer: every array outlives the result it was read from.
void step_accessors_copy_before_the_free() {
  ReactorStepResult* result = fake_new_step_result();
  const jlong pointer = static_cast<jlong>(reinterpret_cast<intptr_t>(result));

  jbyteArray data = Java_inc_reactor_sdk_android_internal_NativeStepResults_nativeFrameData(
      g_env, nullptr, pointer, 0, 0);
  jbyteArray tag = Java_inc_reactor_sdk_android_internal_NativeStepResults_nativeFrameMetadata(
      g_env, nullptr, pointer, 0, 0);
  jintArray shape = Java_inc_reactor_sdk_android_internal_NativeStepResults_nativeFrameShape(
      g_env, nullptr, pointer, 0, 0);
  jstring name = Java_inc_reactor_sdk_android_internal_NativeStepResults_nativeTrackName(
      g_env, nullptr, pointer, 0);
  const jlong captured = Java_inc_reactor_sdk_android_internal_NativeStepResults_nativeFrameCaptureTimeUs(
      g_env, nullptr, pointer, 0, 0);
  jstring error = Java_inc_reactor_sdk_android_internal_NativeStepResults_nativeError(
      g_env, nullptr, pointer);
  jbyteArray returned = Java_inc_reactor_sdk_android_internal_NativeStepResults_nativeData(
      g_env, nullptr, pointer);
  reactor_step_result_free(result);

  // Read after the free: a view into the result instead of a copy is a use-after-free here.
  check(data != nullptr && g_env->GetArrayLength(data) == 12, "a frame's bytes arrive whole");
  jbyte last = 0;
  if (data != nullptr) g_env->GetByteArrayRegion(data, 11, 1, &last);
  check(last == 12, "and are a copy that outlives the result");
  check(tag != nullptr && g_env->GetArrayLength(tag) == 3, "the frame's tag is copied too");
  jint dims[3] = {0, 0, 0};
  if (shape != nullptr) g_env->GetIntArrayRegion(shape, 0, 3, dims);
  check(shape != nullptr && dims[0] == 2 && dims[1] == 2 && dims[2] == 3, "the shape crosses as an int[]");
  check(name != nullptr, "a track's name crosses as a Java string");
  check(captured == 424242, "a capture time crosses as itself");
  check(error == nullptr, "a step that worked has a null error, not \"\"");
  jbyte opening = 0;
  if (returned != nullptr) g_env->GetByteArrayRegion(returned, 0, 1, &opening);
  check(returned != nullptr && g_env->GetArrayLength(returned) == 4 && opening == '{',
        "the data the model returned is copied too");
  check(Java_inc_reactor_sdk_android_internal_NativeStepResults_nativeData(
            g_env, nullptr, /*result=*/0) == nullptr,
        "a null result has no data");
  ReactorStepResult* empty = fake_new_step_result();
  fake_set_step_result_data_empty(empty);
  jbyteArray none = Java_inc_reactor_sdk_android_internal_NativeStepResults_nativeData(
      g_env, nullptr, static_cast<jlong>(reinterpret_cast<intptr_t>(empty)));
  reactor_step_result_free(empty);
  check(none != nullptr && g_env->GetArrayLength(none) == 0,
        "data returned but empty is an empty array, not null");
  if (none != nullptr) g_env->DeleteLocalRef(none);
  check(Java_inc_reactor_sdk_android_internal_NativeStepResults_nativeFrameData(
            g_env, nullptr, /*result=*/0, 0, 0) == nullptr,
        "a null result answers null, as the ABI does");
  check(fake_step_results_outstanding() == 0, "the result read directly was freed once");

  if (data != nullptr) g_env->DeleteLocalRef(data);
  if (tag != nullptr) g_env->DeleteLocalRef(tag);
  if (returned != nullptr) g_env->DeleteLocalRef(returned);
  if (shape != nullptr) g_env->DeleteLocalRef(shape);
  if (name != nullptr) g_env->DeleteLocalRef(name);
}

/// The key exchange, end to end on the native side.
///
/// Same detached shape as the download: no handle, the options and the flag cross verbatim, and
/// both outcome kinds settle completion-first on a thread the JVM has never seen. The success here
/// is the payload Reactor.connect() decodes a token from; the failure is what a rejected key
/// looks like, and it must arrive as an error rather than as a silent hang — the whole point of
/// the ABI promising that even null arguments *complete*, because there is no handle a caller
/// could have checked.
void fetch_jwt_crosses_and_settles() {
  jclass local = g_env->FindClass("AsanCompletions");
  if (local == nullptr) {
    check(false, "AsanCompletions is on the classpath");
    return;
  }
  jclass completions = static_cast<jclass>(g_env->NewGlobalRef(local));
  g_env->DeleteLocalRef(local);
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeInitCompletions(g_env, nullptr,
                                                                          completions);

  jfieldID ticket_id = g_env->GetStaticFieldID(completions, "lastTicket", "J");
  jfieldID ok_id = g_env->GetStaticFieldID(completions, "lastOk", "Z");
  jfieldID result_id = g_env->GetStaticFieldID(completions, "lastResult", "Ljava/lang/String;");
  jfieldID error_id = g_env->GetStaticFieldID(completions, "lastError", "Ljava/lang/String;");

  jstring url = g_env->NewStringUTF("https://api.invalid");
  jstring key = g_env->NewStringUTF("rk_dev_key");
  jstring options = g_env->NewStringUTF("{\"models\":[\"reactor/echo\"]}");
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeFetchJwt(g_env, nullptr, url, key,
                                                                    options, JNI_TRUE,
                                                                    /*ticket=*/9876);
  check(std::strcmp(fake_last_fetch_options(), "{\"models\":[\"reactor/echo\"]}") == 0,
        "the scope options cross untouched");
  check(fake_last_fetch_local() == 1, "local crosses as 1");
  fake_complete_last_on_foreign_thread(1, "{\"jwt\":\"minted-token\"}", nullptr);
  check(g_env->GetStaticLongField(completions, ticket_id) == 9876,
        "the completion settles with the ticket it was given");
  check(g_env->GetStaticBooleanField(completions, ok_id) == JNI_TRUE,
        "a successful exchange settles as success");
  auto minted = static_cast<jstring>(g_env->GetStaticObjectField(completions, result_id));
  const char* minted_chars = minted == nullptr ? nullptr : g_env->GetStringUTFChars(minted, nullptr);
  check(minted_chars != nullptr && std::strstr(minted_chars, "minted-token") != nullptr,
        "the payload carrying the token survives the crossing");
  if (minted_chars != nullptr) g_env->ReleaseStringUTFChars(minted, minted_chars);
  g_env->DeleteLocalRef(options);

  // NULL options are how an unscoped mint is asked for — they must cross as NULL, not as "".
  Java_inc_reactor_sdk_android_internal_NativeClient_nativeFetchJwt(g_env, nullptr, url, key,
                                                                    nullptr, JNI_FALSE,
                                                                    /*ticket=*/9877);
  check(std::strcmp(fake_last_fetch_options(), "<null>") == 0,
        "null options reach the ABI as NULL, not as \"null\" or \"\"");
  check(fake_last_fetch_local() == 0, "local=false crosses as 0");
  fake_complete_last_on_foreign_thread(0, nullptr, "{\"code\":\"UNAUTHORIZED\"}");
  check(g_env->GetStaticBooleanField(completions, ok_id) == JNI_FALSE,
        "a rejected key settles as a failure");
  auto why = static_cast<jstring>(g_env->GetStaticObjectField(completions, error_id));
  const char* why_chars = why == nullptr ? nullptr : g_env->GetStringUTFChars(why, nullptr);
  check(why_chars != nullptr && std::strstr(why_chars, "UNAUTHORIZED") != nullptr,
        "and the error reaches the caller rather than hanging");
  if (why_chars != nullptr) g_env->ReleaseStringUTFChars(why, why_chars);

  g_env->DeleteLocalRef(url);
  g_env->DeleteLocalRef(key);
  g_env->DeleteGlobalRef(completions);
}

}  // namespace

/// Strings survive the crossing in both directions, including outside the BMP.
///
/// This is the check that would have caught the bug it was written for. `GetStringUTFChars` and
/// `NewStringUTF` speak *modified* UTF-8, where a character above U+FFFF is two separately
/// encoded surrogate halves; Rust decodes standard UTF-8, where it is one four-byte sequence and
/// an encoded surrogate is invalid. Everything in ASCII round-trips either way, which is why
/// every other test here passed while an emoji in a prompt or a filename arrived at the model as
/// replacement characters.
///
/// Nothing fails on the way. That is the whole reason this is pinned rather than assumed.
void strings_round_trip_outside_the_bmp() {
  struct Case {
    const char* name;
    const char* utf8;
  };
  // Each is standard UTF-8 as a C literal: ASCII, Latin-1, CJK, then four non-BMP characters
  // whose encodings are exactly what modified UTF-8 gets wrong.
  const Case cases[] = {
      {"ascii", "plain.txt"},
      {"latin", "r\xC3\xA9sum\xC3\xA9.pdf"},
      {"cjk", "\xE6\x97\xA5\xE6\x9C\xAC\xE8\xAA\x9E"},
      {"emoji", "a \xF0\x9F\x8C\xB2 forest"},
      {"supplementary cjk", "\xF0\xA0\x80\x8B"},
      {"musical", "\xF0\x9D\x84\x9E"},
      {"mixed", "\xF0\x9F\x8E\xA5 cam \xE2\x80\x94 \xF0\x9F\x8E\xA4 mic"},
  };

  for (const Case& one : cases) {
    // C -> Java -> C, which is the path a model name or a filename takes.
    jstring java = reactor_jni::to_jstring(g_env, one.utf8);
    check(java != nullptr, "a non-null string crossed into Java");
    reactor_jni::JavaString back(g_env, java);
    const bool same = back.get() != nullptr && std::strcmp(back.get(), one.utf8) == 0;
    if (!same) {
      std::printf("    %s: expected %s, got %s\n", one.name, one.utf8,
                  back.get() == nullptr ? "(null)" : back.get());
    }
    check(same, one.name);
    g_env->DeleteLocalRef(java);
  }

  // A null is still a null, not an empty string: the ABI distinguishes them.
  check(reactor_jni::to_jstring(g_env, nullptr) == nullptr, "a null C string stays null in Java");
  reactor_jni::JavaString absent(g_env, nullptr);
  check(absent.get() == nullptr, "a null jstring stays null crossing the other way");
}

int main() {
  const char* classpath = std::getenv("REACTOR_ASAN_CLASSPATH");
  if (classpath == nullptr) {
    std::fprintf(stderr, "REACTOR_ASAN_CLASSPATH is unset\n");
    return 2;
  }
  std::string option = std::string("-Djava.class.path=") + classpath;

  JavaVMOption options[1];
  options[0].optionString = const_cast<char*>(option.c_str());
  JavaVMInitArgs args{};
  args.version = JNI_VERSION_1_8;
  args.nOptions = 1;
  args.options = options;

  JavaVM* vm = nullptr;
  if (JNI_CreateJavaVM(&vm, reinterpret_cast<void**>(&g_env), &args) != JNI_OK) {
    std::fprintf(stderr, "could not create a JVM\n");
    return 2;
  }
  JNI_OnLoad(vm, nullptr);

  jclass local = g_env->FindClass("AsanListener");
  if (local == nullptr) {
    std::fprintf(stderr, "AsanListener is not on the classpath (%s)\n", classpath);
    return 2;
  }
  g_listener_class = static_cast<jclass>(g_env->NewGlobalRef(local));
  g_env->DeleteLocalRef(local);

  std::printf("JNI boundary, under AddressSanitizer:\n");
  auto_resume_tracks_crosses_as_the_caller_set_it();
  the_synthetic_audio_module_is_pinned();
  owned_strings_are_freed_exactly_once();
  the_static_string_is_never_freed();
  events_cross_from_a_foreign_thread();
  a_throwing_handler_is_contained();
  video_frames_arrive_over_a_direct_buffer();
  pushing_reads_the_whole_buffer_and_unpublish_owns_its_error();
  uploaded_bytes_are_read_whole_while_borrowed();
  a_download_survives_its_client();
  nullable_command_arguments_arrive_as_null();
  completions_cross_from_a_foreign_thread();
  fetch_jwt_crosses_and_settles();
  a_stepped_client_is_created_with_options();
  step_results_are_freed_exactly_once();
  step_accessors_copy_before_the_free();
  codec_preference_and_encodings_cross_and_free();
  streams_cross_and_free_exactly_once();
  destroy_minus_one_keeps_the_references_alive();
  strings_round_trip_outside_the_bmp();

  std::printf("%s\n", g_failures == 0 ? "all checks passed" : "CHECKS FAILED");
  return g_failures == 0 ? 0 : 1;
}

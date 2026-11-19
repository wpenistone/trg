#ifndef TRG_H
#define TRG_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct TrgHost TrgHost;
typedef struct TrgFocus TrgFocus;
typedef struct TrgSpan TrgSpan;

enum TrgPolicyPreset {
  TRG_POLICY_INTERACTIVE = 0,
  TRG_POLICY_BALANCED = 1,
  TRG_POLICY_BATTERY_SAVER = 2,
  TRG_POLICY_QUIET_BACKGROUND = 3,
  TRG_POLICY_BATCH_THROUGHPUT = 4
};

enum TrgQosTier {
  TRG_QOS_INTERACTIVE = 0,
  TRG_QOS_NORMAL = 1,
  TRG_QOS_EFFICIENT = 2,
  TRG_QOS_IDLE = 3
};

TrgHost *trg_host_new(bool fast);
void trg_host_free(TrgHost *host);
bool trg_host_set_policy(TrgHost *host, uint8_t preset);
TrgFocus *trg_host_enter_focus(TrgHost *host);
void trg_focus_drop(TrgFocus *focus);
bool trg_host_should_yield(TrgHost *host);
void trg_host_preempt_background(TrgHost *host);
size_t trg_host_decide_threads(TrgHost *host, const char *actuator,
                               const char *op, bool interactive, size_t units,
                               double slo_ms);
TrgSpan *trg_span_begin(TrgHost *host, const char *actuator, const char *op,
                        size_t threads);
double trg_span_finish(TrgSpan *span, size_t completed_units);
bool trg_apply_thread_qos(uint8_t tier);

#ifdef __cplusplus
}
#endif

#endif

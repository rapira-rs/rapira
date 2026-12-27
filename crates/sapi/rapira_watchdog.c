#include "rapira_sapi.h"

#if PHP_VERSION_ID >= 80700
#include <stdatomic.h>
typedef atomic_bool rapira_interrupt_flag;
#define rapira_store_flag atomic_store
#else
#include <Zend/zend_atomic.h>
typedef zend_atomic_bool rapira_interrupt_flag;
#define rapira_store_flag zend_atomic_bool_store_ex
#endif

typedef struct {
    rapira_interrupt_flag *timed_out;
    rapira_interrupt_flag *vm_interrupt;
} rapira_interrupt_flags;

int rapira_timer_signal(void) {
#ifdef RAPIRA_TIMER_SIGNAL
    return RAPIRA_TIMER_SIGNAL;
#else
    return 0;
#endif
}

rapira_interrupt_flags rapira_watchdog_capture(void) {
    return (rapira_interrupt_flags){&EG(timed_out), &EG(vm_interrupt)};
}

void rapira_watchdog_fire(const rapira_interrupt_flags *slot) {
    rapira_store_flag(slot->timed_out, true);
    rapira_store_flag(slot->vm_interrupt, true);
}

void rapira_watchdog_clear(const rapira_interrupt_flags *slot) {
    // The VM also uses vm_interrupt for pending extension callbacks.
    // https://github.com/php/php-src/blob/php-8.6.0/Zend/zend_vm_def.h#L10737-L10753
    rapira_store_flag(slot->timed_out, false);
}

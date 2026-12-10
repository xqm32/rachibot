package bg

import "sync/atomic"

const (
	oneShotPending int32 = iota
	oneShotDelivered
	oneShotDetached
)

var closedOneShotChan = func() chan struct{} {
	ch := make(chan struct{})
	close(ch)
	return ch
}()

type oneShotState[T any] struct {
	state atomic.Int32
	done  chan struct{}
	val   T
}

// OneShotSender is the single-use write endpoint of a binary one-shot handoff session.
type OneShotSender[T any] struct {
	shared *oneShotState[T]
}

// OneShotReceiver is the read/detach endpoint of a binary one-shot handoff session.
type OneShotReceiver[T any] struct {
	shared *oneShotState[T]
}

// NewOneShot creates an affine sender/receiver pair coordinating single-owner handoff
// between an asynchronous producer and a timeout-capable consumer without deadlocks.
func NewOneShot[T any]() (OneShotSender[T], OneShotReceiver[T]) {
	st := &oneShotState[T]{done: make(chan struct{})}
	return OneShotSender[T]{shared: st}, OneShotReceiver[T]{shared: st}
}

// Deliver transfers val to the receiver if the session is still pending.
// Returns false if the receiver has already detached (or Deliver was already called).
func (s OneShotSender[T]) Deliver(val T) bool {
	if s.shared == nil || !s.shared.state.CompareAndSwap(oneShotPending, oneShotDelivered) {
		return false
	}
	s.shared.val = val
	close(s.shared.done)
	return true
}

// IsDetached reports whether the receiver has already detached (or the sender is nil).
func (s OneShotSender[T]) IsDetached() bool {
	if s.shared == nil {
		return true
	}
	return s.shared.state.Load() == oneShotDetached
}

// Done returns a channel that closes when Deliver publishes a value.
func (r OneShotReceiver[T]) Done() <-chan struct{} {
	if r.shared == nil {
		return closedOneShotChan
	}
	return r.shared.done
}

// Value returns the delivered value after Done closes.
func (r OneShotReceiver[T]) Value() (T, bool) {
	if r.shared == nil || r.shared.state.Load() != oneShotDelivered {
		var zero T
		return zero, false
	}
	<-r.shared.done
	return r.shared.val, true
}

// Detach idempotently claims ownership of timeout/cancellation transition.
// If Deliver already won the race, Detach returns the delivered value and true.
// Repeated calls in detached state safely return (zero, false) without blocking.
func (r OneShotReceiver[T]) Detach() (T, bool) {
	var zero T
	if r.shared == nil {
		return zero, false
	}
	if r.shared.state.CompareAndSwap(oneShotPending, oneShotDetached) {
		return zero, false
	}
	if r.shared.state.Load() == oneShotDelivered {
		<-r.shared.done
		return r.shared.val, true
	}
	return zero, false
}

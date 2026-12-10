package bg

import (
	"math/rand/v2"
	"sync"
	"time"
)

const (
	defaultRetryMaxBurst = 10.0
	defaultRetryRatio    = 0.2
)

// RetryBudget prevents retry storms and metastable work amplification by capping
// retries to a fixed fraction of healthy baseline traffic via a token bucket.
type RetryBudget struct {
	mu       sync.Mutex
	tokens   float64
	maxBurst float64
	ratio    float64
}

// NewRetryBudget constructs a RetryBudget granting ratio tokens per normal attempt up to maxBurst.
func NewRetryBudget(maxBurst, ratio float64) *RetryBudget {
	if maxBurst <= 0 {
		maxBurst = defaultRetryMaxBurst
	}
	if ratio <= 0 {
		ratio = defaultRetryRatio
	}
	return &RetryBudget{
		tokens:   maxBurst,
		maxBurst: maxBurst,
		ratio:    ratio,
	}
}

// RecordAttempt credits the budget for a primary attempt so steady traffic sustains retry capacity.
func (b *RetryBudget) RecordAttempt() {
	if b == nil {
		return
	}
	b.mu.Lock()
	b.tokens = min(b.maxBurst, b.tokens+b.ratio)
	b.mu.Unlock()
}

// AllowRetry consumes one retry token and reports whether a retry is permitted.
func (b *RetryBudget) AllowRetry() bool {
	if b == nil {
		return true
	}
	b.mu.Lock()
	defer b.mu.Unlock()
	if b.tokens < 1.0 {
		return false
	}
	b.tokens -= 1.0
	return true
}

// FullJitter computes AWS-recommended Full Jitter backoff: rand[0, min(capDelay, base * 2^attempt)].
func FullJitter(base, capDelay time.Duration, attempt int) time.Duration {
	if base <= 0 {
		return 0
	}
	maxWait := base
	for range max(attempt, 0) {
		if capDelay > 0 && maxWait >= capDelay {
			maxWait = capDelay
			break
		}
		if capDelay > 0 && maxWait > capDelay/2 {
			maxWait = capDelay
			break
		}
		if maxWait > (1<<62)/2 {
			break
		}
		maxWait *= 2
	}
	if capDelay > 0 && maxWait > capDelay {
		maxWait = capDelay
	}
	if maxWait <= 0 {
		return base
	}
	//nolint:gosec // Non-cryptographic jitter to avoid synchronized retry thundering herds.
	return rand.N(maxWait)
}

// DecorrelatedJitter computes decorrelated exponential jitter in [base, min(capDelay, prev*3)].
func DecorrelatedJitter(base, capDelay, prev time.Duration) time.Duration {
	if base <= 0 {
		return 0
	}
	if prev < base {
		prev = base
	}
	hi := prev * 3
	if capDelay > 0 && hi > capDelay {
		hi = capDelay
	}
	if hi <= base {
		return base
	}
	//nolint:gosec // Non-cryptographic jitter for polling/CAS backoff.
	return base + rand.N(hi-base)
}

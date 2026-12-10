package bg

import (
	"math/rand/v2"
	"time"
)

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

package bg

import (
	"sync"
	"testing"
)

func TestOneShotDeliverAndDetach(t *testing.T) {
	tx, rx := NewOneShot[string]()
	if !tx.Deliver("ok") {
		t.Fatal("first Deliver should succeed")
	}
	if tx.Deliver("dup") {
		t.Fatal("second Deliver must fail")
	}
	<-rx.Done()
	got, ok := rx.Value()
	if !ok || got != "ok" {
		t.Fatalf("Value() = (%q, %v), want (ok, true)", got, ok)
	}
	// Detach after Deliver returns delivered outcome.
	got, ok = rx.Detach()
	if !ok || got != "ok" {
		t.Fatalf("Detach() after Deliver = (%q, %v), want (ok, true)", got, ok)
	}
}

func TestOneShotIdempotentDetach(t *testing.T) {
	tx, rx := NewOneShot[int]()
	if v, ok := rx.Detach(); ok || v != 0 {
		t.Fatalf("first Detach = (%d, %v), want (0, false)", v, ok)
	}
	// Calling Detach a second time must return immediately without deadlock.
	if v, ok := rx.Detach(); ok || v != 0 {
		t.Fatalf("second Detach = (%d, %v), want (0, false)", v, ok)
	}
	if tx.Deliver(42) {
		t.Fatal("Deliver after Detach must return false")
	}
}

func TestOneShotConcurrentRace(t *testing.T) {
	for range 200 {
		tx, rx := NewOneShot[int]()
		var wg sync.WaitGroup
		wg.Add(2)
		var deliverWon, detachWon bool
		var detachVal int
		go func() {
			defer wg.Done()
			deliverWon = tx.Deliver(7)
		}()
		go func() {
			defer wg.Done()
			detachVal, detachWon = rx.Detach()
		}()
		wg.Wait()
		if deliverWon != detachWon {
			t.Fatalf("ownership mismatch: deliverWon=%v detachWon=%v", deliverWon, detachWon)
		}
		if deliverWon && detachVal != 7 {
			t.Fatalf("detachVal = %d, want 7", detachVal)
		}
	}
}

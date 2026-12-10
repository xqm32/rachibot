package command

import (
	"fmt"
	"math/rand/v2"
	"strings"
	"testing"
	"time"
)

func TestMergeTodoBoardsMRDTInvariants(t *testing.T) {
	now := time.Date(2026, 12, 10, 10, 0, 0, 0, shanghaiLoc)

	// Case 1: Concurrent additions on both replicas must preserve both items with unique monotonic IDs.
	var base TodoBoard
	_, _ = base.Add("Base task", TodoPrioMed, "2026-12-15", []string{"work"}, "u1", now)

	local := TodoBoard{nextID: base.NextID(), items: base.Items()}
	remote := TodoBoard{nextID: base.NextID(), items: base.Items()}

	// Local adds ID 2 & edits ID 1 priority/tag.
	lAdded, err := local.Add("Local task", TodoPrioLow, "", []string{"local"}, "u1", now.Add(time.Minute))
	if err != nil {
		t.Fatal(err)
	}
	local.Edit(1, None[string](), Some(TodoPrioHigh), None[string](), Some([]string{"work", "urgent"}))

	// Remote also concurrently creates ID 2 & completes ID 1.
	rAdded, err := remote.Add("Remote task", TodoPrioHigh, "", []string{"remote"}, "u2", now.Add(2*time.Minute))
	if err != nil {
		t.Fatal(err)
	}
	if lAdded.ID != 2 || rAdded.ID != 2 {
		t.Fatalf("expected colliding ID=2 before merge, got l=%d r=%d", lAdded.ID, rAdded.ID)
	}
	remote.SetDone(1, true, now.Add(3*time.Minute))

	merged := MergeTodoBoards(base, local, remote)
	if merged.Len() != 3 || merged.NextID() != 4 {
		t.Fatalf("merged Len=%d NextID=%d, want 3 / 4", merged.Len(), merged.NextID())
	}
	it1, ok := merged.Find(1)
	if !ok || !it1.Done || it1.Priority != TodoPrioHigh || len(it1.Tags) != 2 {
		t.Fatalf("merged item #1 lost disjoint edits: %+v", it1)
	}

	// Case 2: Randomized 300-trial 3-way merge convergence & structural invariants check.
	rng := rand.New(rand.NewPCG(4242, 77))
	prios := []TodoPriority{"", TodoPrioHigh, TodoPrioMed, TodoPrioLow}
	applyRandomOps := func(b *TodoBoard, actor string, baseTS time.Time) {
		for k := range 4 {
			ts := baseTS.Add(time.Duration(k+1) * time.Minute)
			items := b.Items()
			switch rng.IntN(5) {
			case 0, 1:
				_, _ = b.Add(fmt.Sprintf("%s-task-%d", actor, rng.IntN(100)), prios[rng.IntN(len(prios))], "", []string{actor}, actor, ts)
			case 2:
				if len(items) > 0 {
					id := items[rng.IntN(len(items))].ID
					b.SetDone(id, rng.IntN(2) == 0, ts)
				}
			case 3:
				if len(items) > 0 {
					id := items[rng.IntN(len(items))].ID
					b.Edit(id, Some(fmt.Sprintf("%s-edit", actor)), None[TodoPriority](), None[string](), None[[]string]())
				}
			case 4:
				if len(items) > 0 {
					id := items[rng.IntN(len(items))].ID
					b.Remove(id)
				}
			}
		}
	}

	for trial := range 300 {
		var anc TodoBoard
		for i := range 3 {
			_, _ = anc.Add(fmt.Sprintf("anc-%d-%d", trial, i), prios[rng.IntN(len(prios))], "", []string{"seed"}, "u0", now)
		}
		repA := TodoBoard{nextID: anc.NextID(), items: anc.Items()}
		repB := TodoBoard{nextID: anc.NextID(), items: anc.Items()}
		applyRandomOps(&repA, "A", now)
		applyRandomOps(&repB, "B", now)

		res := MergeTodoBoards(anc, repA, repB)
		seenIDs := make(map[int]struct{}, res.Len())
		for _, it := range res.Items() {
			if it.ID <= 0 || it.ID >= res.NextID() {
				t.Fatalf("trial %d: item ID %d outside [1, %d)", trial, it.ID, res.NextID())
			}
			if _, dup := seenIDs[it.ID]; dup {
				t.Fatalf("trial %d: duplicate ID %d after MergeTodoBoards", trial, it.ID)
			}
			seenIDs[it.ID] = struct{}{}
			if it.Done != (it.DoneAt != nil) {
				t.Fatalf("trial %d: Done (%v) != (DoneAt != nil) on %+v", trial, it.Done, it)
			}
		}
	}
}

func TestExtractJSONObjectLinearOnAdversarialBraces(t *testing.T) {
	evil := strings.Repeat("{", 20000) + `{"reply":"ok","actions":[]} trailing`
	got, ok := extractJSONObject(evil)
	if !ok || got != `{"reply":"ok","actions":[]}` {
		t.Fatalf("extractJSONObject(evil) = (%q, %v)", got, ok)
	}
}

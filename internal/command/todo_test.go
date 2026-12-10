package command

import (
	"encoding/json"
	"fmt"
	"math/rand/v2"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
	"github.com/xqm32/rachibot/internal/store"
)

func TestTodoBoardPureOperations(t *testing.T) {
	now := time.Date(2026, 12, 10, 9, 0, 0, 0, shanghaiLoc)
	var b TodoBoard

	it1, err := b.Add("交水电费", TodoPrioHigh, "2026-12-09", []string{"生活", "#生活"}, "u1", now)
	if err != nil {
		t.Fatalf("Add failed: %v", err)
	}
	if it1.ID != 1 || len(it1.Tags) != 1 || it1.Tags[0] != "生活" {
		t.Fatalf("unexpected item1: %#v", it1)
	}
	it2, err := b.Add("买牛奶", TodoPrioLow, "2026-12-15", nil, "u1", now)
	if err != nil {
		t.Fatalf("Add 2 failed: %v", err)
	}

	if _, ok := b.SetDone(it2.ID, true, now); !ok {
		t.Fatal("SetDone failed")
	}
	if _, ok := b.Remove(it2.ID); !ok {
		t.Fatal("Remove failed")
	}
	it3, err := b.Add("写周报", TodoPrioMed, "", nil, "u1", now)
	if err != nil {
		t.Fatalf("Add 3 failed: %v", err)
	}
	if it3.ID != 3 {
		t.Fatalf("expected monotonic ID 3, got %d", it3.ID)
	}

	rendered := formatTodoBoard(b, "pending", false, now)
	if !strings.Contains(rendered, "⚠️已逾期") || !strings.Contains(rendered, "🔴 交水电费") {
		t.Fatalf("unexpected formatted board:\n%s", rendered)
	}
	// Higher priority comes first.
	if strings.Index(rendered, "#1") > strings.Index(rendered, "#3") {
		t.Fatalf("expected #1 high before #3 med:\n%s", rendered)
	}
}

func TestExtractJSONAndApplyActions(t *testing.T) {
	now := time.Date(2026, 12, 10, 9, 0, 0, 0, shanghaiLoc)
	kv := newMemKV()
	scope := "u1"

	rawFence := "好的，已整理：\n```json\n{\"reply\":\"已为你添加并完成第1项\",\"actions\":[{\"op\":\"add\",\"title\":\"买\" ,\"priority\":\"p1\",\"due\":\"2026-12-11\"},{\"op\":\"done\",\"id\":99}]}\n```"
	out, err := ApplyTodoAIResponse(t.Context(), kv, scope, false, TodoModeApply, "u1", rawFence, "gemini/gemini-2.5-flash", now)
	if err != nil {
		t.Fatalf("ApplyTodoAIResponse failed: %v", err)
	}
	for _, want := range []string{
		"已为你添加并完成第1项",
		"📝 清单变更：",
		"➕ #1 买",
		"⚠️ 待办 #99 不存在",
		"1 未完成 / 0 已完成",
		"🤖 模型：gemini/gemini-2.5-flash",
	} {
		if !strings.Contains(out, want) {
			t.Fatalf("missing %q in output:\n%s", want, out)
		}
	}

	// Preview mode must not persist.
	previewOut, err := ApplyTodoAIResponse(t.Context(), kv, scope, false, TodoModePreview, "u1", `{"reply":"预览拆解","actions":[{"op":"add","title":"子任务A"}]}`, "openai/gpt-5", now)
	if err != nil {
		t.Fatalf("preview ApplyTodoAIResponse failed: %v", err)
	}
	if !strings.Contains(previewOut, "👀 预览变更（未保存）") || !strings.Contains(previewOut, "2 未完成") {
		t.Fatalf("unexpected preview out:\n%s", previewOut)
	}
	loaded, err := loadTodoBoard(t.Context(), kv, scope)
	if err != nil || loaded.Len() != 1 {
		t.Fatalf("preview unexpectedly persisted items: %+v, err=%v", loaded.Items(), err)
	}

	// Plain text non-JSON degrades gracefully.
	plainOut, err := ApplyTodoAIResponse(t.Context(), kv, scope, false, TodoModeApply, "u1", "暂不需要修改清单。", "gemini/gemini-2.5-flash", now)
	if err != nil || !strings.Contains(plainOut, "暂不需要修改清单") || !strings.Contains(plainOut, "🤖 模型：gemini/gemini-2.5-flash") {
		t.Fatalf("unexpected plain fallback: (%q, %v)", plainOut, err)
	}
}

func TestTodoShortCircuitCRUDAndGroupScope(t *testing.T) {
	now := time.Date(2026, 12, 10, 9, 0, 0, 0, shanghaiLoc)
	d := &Deps{KV: newMemKV(), Clock: func() time.Time { return now }}
	ctx := t.Context()

	run := func(msg, ref string) (model.Response, bool, error) {
		inv, err := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: msg, Ref: ref})
		if err != nil {
			t.Fatalf("dsl.Parse(%q) failed: %v", msg, err)
		}
		return RunShortCircuit(ctx, d, inv)
	}

	// Add with priority and due tags
	resp, handled, err := run("#p1#due:2026-12-12 todo add 提交报销", "")
	if err != nil || !handled || !strings.Contains(model.ResponseText(resp), "🔴 提交报销 · 📅 2026-12-12") {
		t.Fatalf("add = (%q, %v, %v)", model.ResponseText(resp), handled, err)
	}

	// Alias td + reply Ref
	resp, handled, err = run("td add", "买咖啡豆")
	if err != nil || !handled || !strings.Contains(model.ResponseText(resp), "#2 买咖啡豆") {
		t.Fatalf("td add = (%q, %v, %v)", model.ResponseText(resp), handled, err)
	}

	// List includes inline buttons for pending tasks
	resp, handled, err = run("待办", "")
	if err != nil || !handled || !strings.Contains(model.ResponseText(resp), "2 未完成 / 0 已完成") {
		t.Fatalf("list = (%q, %v, %v)", model.ResponseText(resp), handled, err)
	}
	tr, ok := resp.(model.TextResponse)
	if !ok || len(tr.Buttons) == 0 {
		t.Fatalf("expected inline buttons on todo list, got %#v", resp)
	}

	// Group scope isolation via both #group and `todo group`
	resp, handled, err = run("#group todo add 群活动筹备", "")
	if err != nil || !handled || !strings.Contains(model.ResponseText(resp), "#1 群活动筹备") {
		t.Fatalf("group add = (%q, %v, %v)", model.ResponseText(resp), handled, err)
	}
	resp, handled, err = run("todo group add 购买饮料", "")
	if err != nil || !handled || !strings.Contains(model.ResponseText(resp), "#2 购买饮料") {
		t.Fatalf("todo group add = (%q, %v, %v)", model.ResponseText(resp), handled, err)
	}
	resp, handled, err = run("todo group", "")
	if err != nil || !handled || !strings.Contains(model.ResponseText(resp), "群待办清单（2 未完成") {
		t.Fatalf("todo group list = (%q, %v, %v)", model.ResponseText(resp), handled, err)
	}

	// Edit, prio, due, multi-done, empty `todo done` view, clear
	if _, _, err := run("todo edit 2 买意式咖啡豆", ""); err != nil {
		t.Fatal(err)
	}
	if _, _, err := run("todo prio 2 p2", ""); err != nil {
		t.Fatal(err)
	}
	if _, _, err := run("todo due 2 2026-12-20", ""); err != nil {
		t.Fatal(err)
	}
	resp, _, err = run("todo done 1 2", "")
	if err != nil || !strings.Contains(model.ResponseText(resp), "✅ #1") || !strings.Contains(model.ResponseText(resp), "✅ #2") {
		t.Fatalf("multi done = (%q, %v)", model.ResponseText(resp), err)
	}
	resp, handled, err = run("todo done", "")
	if err != nil || !handled || !strings.Contains(model.ResponseText(resp), "2 已完成") || !strings.Contains(model.ResponseText(resp), "#1") {
		t.Fatalf("empty todo done view = (%q, %v, %v)", model.ResponseText(resp), handled, err)
	}
	resp, _, err = run("todo clear", "")
	if err != nil || !strings.Contains(model.ResponseText(resp), "已清理 2 条已完成待办") {
		t.Fatalf("clear = (%q, %v)", model.ResponseText(resp), err)
	}

	// AI subcommand must NOT short-circuit
	_, handled, err = run("todo ai 帮我加个任务", "")
	if err != nil || handled {
		t.Fatalf("todo ai should pass through to Stage 2, got handled=%v err=%v", handled, err)
	}
}

func TestTodoModelSelectionAndDirectCASReplay(t *testing.T) {
	now := time.Date(2026, 12, 10, 9, 0, 0, 0, shanghaiLoc)
	kv := newMemKV()
	d := &Deps{KV: kv, Clock: func() time.Time { return now }}
	ctx := t.Context()

	// Unconfigured /todo and / returns clear guidance mentioning set /todo
	invNone, _ := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: "todo ai 加个会"})
	if _, err := RunEnrichers(ctx, d, invNone); err == nil || !strings.Contains(err.Error(), "set /todo") {
		t.Fatalf("expected unconfigured todo model error, got %v", err)
	}

	// Default `/` fallback works when /todo is not set
	_ = kv.Set(ctx, store.AliasKey(""), "gemini/gemini-2.5-flash")
	outDefault, err := RunEnrichers(ctx, d, invNone)
	if err != nil {
		t.Fatalf("default / fallback err = %v", err)
	}
	if cont := outDefault.(ContinueOutcome).Delta; cont.RouteOverride != "" {
		t.Fatalf("expected RouteOverride=\"\" (bot default), got %q", cont.RouteOverride)
	}

	// Global `/todo` overrides `/`
	_ = kv.Set(ctx, store.AliasKey("todo"), "anthropic/claude-sonnet-4")
	outTodo, err := RunEnrichers(ctx, d, invNone)
	if err != nil {
		t.Fatalf("/todo RouteOverride err = %v", err)
	}
	if cont := outTodo.(ContinueOutcome).Delta; cont.RouteOverride != "todo" {
		t.Fatalf("expected RouteOverride=\"todo\", got %q", cont.RouteOverride)
	}

	// `todo group ai ...` consumes group tags cleanly
	invGrp, _ := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: "#p1 todo group ai 买矿泉水"})
	outGrp, err := RunEnrichers(ctx, d, invGrp)
	if err != nil {
		t.Fatalf("todo group ai err = %v", err)
	}
	erGrp := outGrp.(ContinueOutcome).Delta
	for _, consumedTag := range []string{"group", "preview", "p1", "due"} {
		if !slices.Contains(erGrp.ConsumedTags, consumedTag) {
			t.Fatalf("expected %q in ConsumedTags: %v", consumedTag, erGrp.ConsumedTags)
		}
	}

	// Explicit /model beats default model
	invExplicit, _ := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: "/c todo ai 加个会"})
	outExplicit, err := RunEnrichers(ctx, d, invExplicit)
	if err != nil {
		t.Fatalf("explicit RunEnrichers err = %v", err)
	}
	if erExplicit := outExplicit.(ContinueOutcome).Delta; erExplicit.RouteOverride != "" {
		t.Fatalf("expected empty RouteOverride for explicit model, got %q", erExplicit.RouteOverride)
	}

	// Direct CAS replay against concurrently mutated live board assigns accurate live IDs
	_, err = updateTodoBoard(ctx, kv, "u1", func(b *TodoBoard) (bool, error) {
		_, addErr := b.Add("并发先写入的 #1", "", "", nil, "u2", now)
		return addErr == nil, addErr
	})
	if err != nil {
		t.Fatal(err)
	}
	aiOut, err := ApplyTodoAIResponse(ctx, kv, "u1", false, TodoModeApply, "u1", `{"reply":"ok","actions":[{"op":"add","title":"后发写入"}]}`, "m", now)
	if err != nil || !strings.Contains(aiOut, "➕ #2 后发写入") {
		t.Fatalf("direct CAS replay should assign #2 on live board, got: %q (err=%v)", aiOut, err)
	}
}

func TestTodoBoardStateMachineModelCheck(t *testing.T) {
	rng := rand.New(rand.NewPCG(20261210, 42))
	baseTime := time.Date(2026, 12, 10, 8, 0, 0, 0, shanghaiLoc)
	var b TodoBoard
	prevNextID := b.NextID()

	assertInvariants := func(step int) {
		t.Helper()
		if b.NextID() < prevNextID || b.NextID() < 1 {
			t.Fatalf("step %d: NextID regressed from %d to %d", step, prevNextID, b.NextID())
		}
		prevNextID = b.NextID()
		items := b.Items()
		if len(items) > maxTodoItems {
			t.Fatalf("step %d: len=%d exceeds %d", step, len(items), maxTodoItems)
		}
		seenID := make(map[int]struct{}, len(items))
		var pending, done int
		for _, it := range items {
			if it.ID <= 0 || it.ID >= b.NextID() {
				t.Fatalf("step %d: item ID %d out of range [1, %d)", step, it.ID, b.NextID())
			}
			if _, dup := seenID[it.ID]; dup {
				t.Fatalf("step %d: duplicate ID %d", step, it.ID)
			}
			seenID[it.ID] = struct{}{}
			if it.Done != (it.DoneAt != nil) {
				t.Fatalf("step %d: Done (%v) != (DoneAt != nil) on item %+v", step, it.Done, it)
			}
			if it.Done {
				done++
			} else {
				pending++
			}
		}
		gotP, gotD := b.Counts()
		if gotP != pending || gotD != done || gotP+gotD != b.Len() {
			t.Fatalf("step %d: Counts=(%d,%d) Len=%d mismatch (%d,%d)", step, gotP, gotD, b.Len(), pending, done)
		}
		// JSON round-trip preserves structure and NextID invariant.
		raw, err := json.Marshal(b)
		if err != nil {
			t.Fatalf("step %d: Marshal failed: %v", step, err)
		}
		var decoded TodoBoard
		if err := json.Unmarshal(raw, &decoded); err != nil {
			t.Fatalf("step %d: Unmarshal failed: %v", step, err)
		}
		if decoded.NextID() != b.NextID() || decoded.Len() != b.Len() {
			t.Fatalf("step %d: JSON round-trip mismatch: %+v vs %+v", step, decoded, b)
		}
	}

	prios := []TodoPriority{"", TodoPrioHigh, TodoPrioMed, TodoPrioLow}
	for step := range 500 {
		now := baseTime.Add(time.Duration(step) * time.Minute)
		op := rng.IntN(7)
		items := b.Items()
		switch op {
		case 0, 1:
			_, _ = b.Add(fmt.Sprintf("Task-%d-%s", step, strings.Repeat("x", rng.IntN(10)+1)),
				prios[rng.IntN(len(prios))], "2026-12-12", []string{"tag"}, "u1", now)
		case 2:
			if len(items) > 0 {
				id := items[rng.IntN(len(items))].ID
				b.SetDone(id, rng.IntN(2) == 0, now)
			}
		case 3:
			if len(items) > 0 {
				id := items[rng.IntN(len(items))].ID
				newTitle := fmt.Sprintf("Edited-%d", step)
				prio := prios[rng.IntN(len(prios))]
				b.Edit(id, &newTitle, &prio, nil, nil)
			}
		case 4:
			if len(items) > 0 {
				id := items[rng.IntN(len(items))].ID
				b.Remove(id)
			}
		case 5:
			b.ClearDone()
		case 6:
			if step%97 == 0 {
				b.ClearAll()
			}
		}
		assertInvariants(step)
	}
}

func TestTodoBoardIdempotencyAndUnmarshalRepair(t *testing.T) {
	t1 := time.Date(2026, 12, 10, 9, 0, 0, 0, shanghaiLoc)
	t2 := t1.Add(30 * time.Minute)
	var b TodoBoard
	it, err := b.Add("写设计文档", TodoPrioMed, "2026-12-12", []string{"work"}, "u1", t1)
	if err != nil {
		t.Fatal(err)
	}
	doneIt, ok := b.SetDone(it.ID, true, t1)
	if !ok || doneIt.DoneAt == nil {
		t.Fatalf("expected DoneAt set, got %#v", doneIt)
	}
	// Repeating SetDone(id, true, t2) must preserve original DoneAt and report no AI delta.
	againIt, ok := b.SetDone(it.ID, true, t2)
	if !ok || againIt.DoneAt == nil || !againIt.DoneAt.Equal(*doneIt.DoneAt) {
		t.Fatalf("SetDone not idempotent on DoneAt: got %v want %v", againIt.DoneAt, doneIt.DoneAt)
	}
	sameTitle := "写设计文档"
	logs, warnings, changed := applyTodoActionsLocale(i18n.Zh, &b, []TodoAction{
		SetTodoDoneAction{ID: it.ID, Done: true},
		EditTodoAction{ID: it.ID},
		EditTodoAction{ID: it.ID, Title: &sameTitle},
	}, "u1", t2)
	if changed || len(logs) != 0 || len(warnings) != 0 {
		t.Fatalf("expected no-op actions to produce changed=false, got changed=%v logs=%v warnings=%v", changed, logs, warnings)
	}

	// UnmarshalJSON repairs corrupt persisted invariants without mutating value-receiver inputs.
	corruptJSON := `{"nextId":1,"items":[{"id":0,"title":"bad"},{"id":2,"title":"done-no-ts","done":true,"createdAt":"2026-12-10T01:00:00Z"},{"id":2,"title":"dup-id","done":false},{"id":3,"title":"pending-with-ts","done":false,"doneAt":"2026-12-10T02:00:00Z"}]}`
	var loaded TodoBoard
	if err := json.Unmarshal([]byte(corruptJSON), &loaded); err != nil {
		t.Fatalf("Unmarshal corrupt JSON failed: %v", err)
	}
	if loaded.NextID() != 4 || loaded.Len() != 2 {
		t.Fatalf("repaired board NextID=%d Len=%d, want NextID=4 Len=2", loaded.NextID(), loaded.Len())
	}
	items := loaded.Items()
	if !items[0].Done || items[0].DoneAt == nil {
		t.Fatalf("expected item #2 DoneAt repaired, got %#v", items[0])
	}
	if items[1].Done || items[1].DoneAt != nil {
		t.Fatalf("expected item #3 DoneAt cleared, got %#v", items[1])
	}
}

func TestTodoEdgeCasesAndRegressions(t *testing.T) {
	now := time.Date(2026, 12, 10, 9, 0, 0, 0, shanghaiLoc)

	// 1. Fenced JSON scanning handles empty fences, inline fences, and multiline JSON without info string.
	for _, raw := range []string{
		"```json\n```\n```json\n{\"reply\":\"after-empty\",\"actions\":[]}\n```",
		"```{\"reply\":\"inline\",\"actions\":[]}```",
		"```\n{\"reply\":\"no-lang\",\"actions\":[]}\n```",
	} {
		parsed, ok := parseTodoAIResponse(i18n.En, raw)
		if !ok || parsed.Reply == "" {
			t.Fatalf("parseTodoAIResponse(%q) failed: (%+v, %v)", raw, parsed, ok)
		}
	}

	// 2. AI edit with priority: "" clears priority; unknown action warning is localized.
	kv := newMemKV()
	d := &Deps{KV: kv, Clock: func() time.Time { return now }}
	invAdd, _ := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: "#p1 todo add task one"})
	if _, _, err := RunShortCircuit(t.Context(), d, invAdd); err != nil {
		t.Fatal(err)
	}

	out, err := ApplyTodoAIResponse(t.Context(), kv, "u1", false, TodoModeApply, "u1",
		`{"reply":"cleared","actions":[{"op":"edit","id":1,"priority":""},{"op":"bogus"}]}`, "m", now)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(out, "已忽略未知动作：bogus") {
		t.Fatalf("expected localized zh warning, got:\n%s", out)
	}
	board, err := loadTodoBoard(t.Context(), kv, "u1")
	if err != nil {
		t.Fatal(err)
	}
	if it, ok := board.Find(1); !ok || it.Priority != "" {
		t.Fatalf("expected priority cleared by AI edit, got %+v (ok=%v)", it, ok)
	}

	// 3. todo edit with whitespace-only newTitle (no tags) is rejected without modifying KV.
	invBadEdit, _ := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: "todo edit 1   "})
	if _, handled, err := RunShortCircuit(t.Context(), d, invBadEdit); !handled || err == nil {
		t.Fatalf("expected usage error for whitespace-only edit title, got handled=%v err=%v", handled, err)
	}
}

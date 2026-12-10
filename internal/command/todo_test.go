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

	// List
	resp, handled, err = run("待办", "")
	if err != nil || !handled || !strings.Contains(model.ResponseText(resp), "2 未完成 / 0 已完成") {
		t.Fatalf("list = (%q, %v, %v)", model.ResponseText(resp), handled, err)
	}

	// Group scope isolation
	resp, handled, err = run("#group todo add 群活动筹备", "")
	if err != nil || !handled || !strings.Contains(model.ResponseText(resp), "#1 群活动筹备") {
		t.Fatalf("group add = (%q, %v, %v)", model.ResponseText(resp), handled, err)
	}
	resp, handled, err = run("#group todo", "")
	if err != nil || !handled || !strings.Contains(model.ResponseText(resp), "群待办清单（1 未完成") {
		t.Fatalf("group list = (%q, %v, %v)", model.ResponseText(resp), handled, err)
	}

	// Edit, prio, due, multi-done, clear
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

func TestTodoModelSelectionPriorityAndConfig(t *testing.T) {
	now := time.Date(2026, 12, 10, 9, 0, 0, 0, shanghaiLoc)
	kv := newMemKV()
	d := &Deps{KV: kv, Clock: func() time.Time { return now }}
	ctx := t.Context()

	_ = kv.Set(ctx, store.AliasKey("g"), "gemini/gemini-2.5-flash")
	_ = kv.Set(ctx, store.AliasKey("c"), "anthropic/claude-sonnet-4")

	runShort := func(msg string) (string, error) {
		inv, err := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: msg})
		if err != nil {
			return "", err
		}
		resp, handled, err := RunShortCircuit(ctx, d, inv)
		if !handled && err == nil {
			t.Fatalf("expected short-circuit for %q", msg)
		}
		return model.ResponseText(resp), err
	}

	// Reject nonexistent alias
	if _, err := runShort("todo model nonexistent"); err == nil || !strings.Contains(err.Error(), "未找到模型别名") {
		t.Fatalf("expected missing alias error, got %v", err)
	}

	// Set personal model via alias
	out, err := runShort("todo model g")
	if err != nil || !strings.Contains(out, "个人待办 AI 默认模型：/g") || !strings.Contains(out, "gemini/gemini-2.5-flash") {
		t.Fatalf("set personal model = (%q, %v)", out, err)
	}

	// Set global /todo model
	out, err = runShort("#global todo model c")
	if err != nil || !strings.Contains(out, "全局待办默认模型（/todo）：c") {
		t.Fatalf("set global model = (%q, %v)", out, err)
	}

	// Set group model directly
	out, err = runShort("#group todo model openai/gpt-5")
	if err != nil || !strings.Contains(out, "群组待办 AI 默认模型：openai/gpt-5") {
		t.Fatalf("set group model = (%q, %v)", out, err)
	}

	// Check group priority in RunEnrichers: #group uses openai/gpt-5 over personal /g
	invGrp, _ := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: "#group todo ai 加个会"})
	outGrp, err := RunEnrichers(ctx, d, invGrp)
	if err != nil {
		t.Fatalf("group RunEnrichers err = %v", err)
	}
	erGrp := outGrp.(ContinueOutcome).Delta
	if erGrp.RouteOverride != "openai/gpt-5" {
		t.Fatalf("group RouteOverride = %q", erGrp.RouteOverride)
	}

	// Personal AI uses /g
	invPers, _ := dsl.Parse(model.Request{QQ: "u1", Group: "g1", Msg: "todo ai 加个会"})
	outPers, err := RunEnrichers(ctx, d, invPers)
	if err != nil {
		t.Fatalf("personal RunEnrichers err = %v", err)
	}
	erPers := outPers.(ContinueOutcome).Delta
	if erPers.RouteOverride != "g" {
		t.Fatalf("personal RouteOverride = %q", erPers.RouteOverride)
	}

	// Reset personal -> falls back to global /todo
	out, err = runShort("todo model reset")
	if err != nil || !strings.Contains(out, "回退至：/todo（全局 /todo）") {
		t.Fatalf("reset personal model = (%q, %v)", out, err)
	}

	// Check all todo tags are consumed so loadInstructions won't look up key:#group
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
	erExplicit := outExplicit.(ContinueOutcome).Delta
	if erExplicit.RouteOverride != "" {
		t.Fatalf("expected empty RouteOverride for explicit model, got %q", erExplicit.RouteOverride)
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
				b.Edit(id, Some(newTitle), Some(prios[rng.IntN(len(prios))]), None[string](), None[[]string]())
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

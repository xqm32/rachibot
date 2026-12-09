package command

import (
	"context"
	"strings"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/model"
)

func handleCalc(_ context.Context, _ *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	expr, err := mustNonEmptyArg(rest, inv.Ref, "/xcalc <数学表达式>", "/xcalc (2^10 + 15) * 3")
	if err != nil {
		return nil, err
	}
	out, err := evalCalcExpr(expr)
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}

func handleCIDR(_ context.Context, _ *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	arg, err := mustNonEmptyArg(rest, inv.Ref, "/xcidr <IP/前缀长度>", "/xcidr 192.168.1.0/24")
	if err != nil {
		return nil, err
	}
	out, err := formatCIDRInfo(arg)
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}

func handleCron(_ context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	expr, err := mustNonEmptyArg(rest, inv.Ref, "/xcron <分 时 日 月 周>（或 @daily 等宏）", "/xcron */5 * * * *")
	if err != nil {
		return nil, err
	}
	out, err := formatCronSchedule(expr, d.now())
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}

func handleB64Encode(_ context.Context, _ *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	input := rest
	if input == "" {
		input = inv.Ref
	}
	if input == "" {
		return nil, usageError("/xb64e <文本>（或回复消息）", "/xb64e hello rachibot")
	}
	return textResp(encodeBase64(input)), nil
}

func handleB64Decode(_ context.Context, _ *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	raw, err := mustNonEmptyArg(rest, inv.Ref, "/xb64d <Base64字符串>（或回复消息）", "/xb64d aGVsbG8=")
	if err != nil {
		return nil, err
	}
	out, err := decodeBase64Flexible(raw)
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}

func handleHash(_ context.Context, _ *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	algo := "sha256"
	for _, k := range []string{"sha256", "sha384", "sha512", "crc32"} {
		if inv.Tags.Has(k) {
			algo = k
			break
		}
	}
	first, tail := splitArg(rest)
	switch strings.ToLower(first) {
	case "sha256", "sha384", "sha512", "crc32":
		algo = strings.ToLower(first)
		rest = tail
	}
	if rest == "" {
		rest = inv.Ref
	}
	if rest == "" {
		return nil, usageError("/xhash [sha256|sha384|sha512|crc32] <文本>", "/xhash sha256 hello")
	}
	out, err := computeHash(algo, rest)
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}

func handleUUID(_ context.Context, _ *Deps, _ dsl.Invocation, rest string) (model.Response, error) {
	out, err := generateUUIDs(rest)
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}

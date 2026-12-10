package dsl

import (
	"strings"
	"testing"
)

func TestExtractText(t *testing.T) {
	html := `<html><body><h1>Title</h1><p>Hello <b>world</b>!</p></body></html>`
	got, err := ExtractText(strings.NewReader(html))
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	want := "TitleHello world!"
	if got != want {
		t.Fatalf("ExtractText = %q, want %q", got, want)
	}
}

func TestExtractCompactText(t *testing.T) {
	html := `<html><body>  <p>Hello   <b> world </b></p>
	<span>!</span> </body></html>`
	got, err := ExtractCompactText(strings.NewReader(html))
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if got != "Helloworld!" {
		t.Fatalf("ExtractCompactText = %q, want %q", got, "Helloworld!")
	}
}

func TestExtractElementTextByID(t *testing.T) {
	html := `<html><body><div id="nav">ignore</div><div id="js_content"><p>Article<br><img src="a.png"></p><span>Body</span></div><div>tail</div></body></html>`
	got, err := ExtractElementTextByID(strings.NewReader(html), "js_content")
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	want := "ArticleBody"
	if got != want {
		t.Fatalf("ExtractElementTextByID = %q, want %q", got, want)
	}

	// Stray closing tag and unclosed <p> siblings must not truncate #js_content early.
	malformed := `<div id="js_content"><p>First<p>Second</span><div>Nested</div></div><footer>Footer</footer>`
	gotMalformed, err := ExtractElementTextByID(strings.NewReader(malformed), "js_content")
	if err != nil {
		t.Fatalf("unexpected malformed html error: %v", err)
	}
	if gotMalformed != "FirstSecondNested" {
		t.Fatalf("malformed ExtractElementTextByID = %q, want %q", gotMalformed, "FirstSecondNested")
	}

	// Nesting deeper than maxHTMLStackDepth (256) must preserve balanced tracking without premature truncation.
	deepOpen := strings.Repeat("<div>", 300)
	deepClose := strings.Repeat("</div>", 300)
	deepHTML := `<div id="js_content">` + deepOpen + `DeepCore` + deepClose + `<span>AfterDeep</span></div><div>Outside</div>`
	gotDeep, err := ExtractElementTextByID(strings.NewReader(deepHTML), "js_content")
	if err != nil {
		t.Fatalf("unexpected deep html error: %v", err)
	}
	if gotDeep != "DeepCoreAfterDeep" {
		t.Fatalf("deep ExtractElementTextByID = %q, want %q", gotDeep, "DeepCoreAfterDeep")
	}

	// Unclosed <p>, unclosed <span> inside <div>, and stray </bogus> at >256 nesting depth.
	deepComplex := `<div id="js_content">` + deepOpen + `<p>P1<p>P2<span><b>Inner</span></bogus></div>` + strings.Repeat("</div>", 299) + `<span>AfterComplex</span></div><div>Outside</div>`
	gotComplex, err := ExtractElementTextByID(strings.NewReader(deepComplex), "js_content")
	if err != nil {
		t.Fatalf("unexpected deep complex html error: %v", err)
	}
	if gotComplex != "P1P2InnerAfterComplex" {
		t.Fatalf("deep complex ExtractElementTextByID = %q, want %q", gotComplex, "P1P2InnerAfterComplex")
	}

	gotSelfClosing, err := ExtractElementTextByID(strings.NewReader(`<div id="js_content"/><div>After</div>`), "js_content")
	if err != nil || gotSelfClosing != "" {
		t.Fatalf("self-closing ExtractElementTextByID = (%q, %v), want (\"\", nil)", gotSelfClosing, err)
	}

	// Stray void end tags (</br>, </img>) at >1280 overflow depth must not corrupt overflowDepth.
	veryDeepOpen := strings.Repeat("<div>", 1300)
	veryDeepClose := strings.Repeat("</div>", 1300)
	voidAtOverflow := `<div id="js_content">` + veryDeepOpen + `Core</br></img>` + veryDeepClose + `<span>AfterOverflow</span></div><div>Outside</div>`
	gotOverflow, err := ExtractElementTextByID(strings.NewReader(voidAtOverflow), "js_content")
	if err != nil {
		t.Fatalf("unexpected voidAtOverflow html error: %v", err)
	}
	if gotOverflow != "CoreAfterOverflow" {
		t.Fatalf("voidAtOverflow ExtractElementTextByID = %q, want %q", gotOverflow, "CoreAfterOverflow")
	}
}

func TestExtractOGImage(t *testing.T) {
	html := `<html><head><meta property="og:title" content="x"><meta property="og:image" content="https://imgs.xkcd.com/comics/test.png" /></head><body>ignored</body></html>`
	got, ok := ExtractOGImage(strings.NewReader(html))
	if !ok {
		t.Fatalf("expected ok=true")
	}
	if got != "https://imgs.xkcd.com/comics/test.png" {
		t.Fatalf("ExtractOGImage = %q", got)
	}

	noOG := `<html><head><title>x</title></head><body><meta property="og:image" content="https://late.example/a.png"></body></html>`
	if _, ok := ExtractOGImage(strings.NewReader(noOG)); ok {
		t.Fatalf("expected early stop at </head>")
	}
}

func FuzzExtractText(f *testing.F) {
	f.Add(`<html><body><h1>Title</h1><p>Hello <b>world</b></p></body></html>`)
	f.Add(`<script>alert(1)</script><div id="js_content">text</div>`)
	f.Add(`<<>>malformed&amp;entity`)
	f.Fuzz(func(_ *testing.T, raw string) {
		_, _ = ExtractText(strings.NewReader(raw))
		_, _ = ExtractCompactText(strings.NewReader(raw))
		_, _ = ExtractElementTextByID(strings.NewReader(raw), "js_content")
		_, _ = ExtractOGImage(strings.NewReader(raw))
	})
}

#!/usr/bin/env perl
# 利用者の config.toml のルートの include に評価用レイヤーを最後に足した config.toml を書く。
#   overlay-include.pl <元の config.toml> <元のディレクトリ> <出力ファイル> <最後に足すエントリ>
# - 元の include（ルート、最初のテーブル見出しより前）の要素は順序を保つ。相対パスは元の
#   ディレクトリ基準の絶対パスにして、overlay の置き場所が変わっても同じファイルを指す。
#   絶対パスと ~/ はそのまま。
# - include が無ければ新しく 1 行足す。ルートに include を 2 つ書くと TOML の重複キーになるので、
#   既にあるときは既存の配列に足す。
# - 標準出力へ元の include の要素（変換後）を 1 行ずつ出す（呼び出し側が provider の所在確認に使う）。
use strict;
use warnings;

my ($src, $dir, $out, $last) = @ARGV;
open my $in, '<', $src or die "$src を読めない: $!\n";
local $/;
my $text = <$in>;
close $in;

sub quote { my $s = shift; $s =~ s/\\/\\\\/g; $s =~ s/"/\\"/g; return "\"$s\""; }

# ルート領域: 最初のテーブル見出し行の手前まで。
my $root_end = length $text;
if ($text =~ /^[ \t]*\[/m) { $root_end = $-[0]; }
my $root = substr($text, 0, $root_end);

my @entries;
my ($from, $to);
if ($root =~ /^([ \t]*include[ \t]*=[ \t]*)\[/m) {
    $from = $-[0];
    my $pos = $+[0];
    my $done = 0;
    while ($pos < length $root) {
        my $rest = substr($root, $pos);
        if ($rest =~ /\A(?:[ \t\r\n,]+|#[^\n]*)/) { $pos += length $&; next; }
        if ($rest =~ /\A\]/) { $pos += 1; $done = 1; last; }
        if ($rest =~ /\A'([^'\n]*)'/) { push @entries, $1; $pos += length $&; next; }
        if ($rest =~ /\A"((?:[^"\\\n]|\\.)*)"/) {
            my $raw = $1;
            $raw =~ s/\\([\\"])/$1/g;
            die "include の要素に未対応のエスケープがある\n" if $raw =~ /\\/;
            push @entries, $raw;
            $pos += length $&;
            next;
        }
        die "include の配列を読めない（文字列と ] だけを扱う）\n";
    }
    die "include の配列が閉じていない\n" unless $done;
    $to = $pos;
}

for my $entry (@entries) {
    next if $entry =~ m{\A/} || $entry =~ m{\A~/};
    $entry = "$dir/$entry";
}
my $list = join(', ', map { quote($_) } (@entries, $last));
my $new;
if (defined $from) {
    # 元の include 行（配列全体）だけを差し替え、ほかの行はそのまま残す。
    $new = substr($root, 0, $from) . "include = [$list]" . substr($root, $to) . substr($text, $root_end);
} else {
    $new = "include = [$list]\n" . $text;
}
open my $fh, '>', $out or die "$out を書けない: $!\n";
print {$fh} $new;
close $fh or die "$out を閉じられない: $!\n";
print "$_\n" for @entries;

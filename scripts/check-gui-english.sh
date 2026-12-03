#!/usr/bin/env bash
# Reject Japanese in GUI-owned Rust strings, not in comments or test fixtures.
set -euo pipefail

if (( $# > 1 )); then
  echo "Usage: $0 [repo-root]" >&2
  exit 2
fi
root=${1:-$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)}
cd -- "$root"

LC_ALL=C perl - <<'PERL'
use strict;
use warnings FATAL => 'all';
use Encode qw(decode FB_CROAK);
use File::Find qw(find);

my $root = 'crates/gui/src';
-d $root or die "$root: GUI source directory not found\n";

# Keep in sync with gui::model::failure_text::contains_japanese.
my $japanese = qr/[\x{3040}-\x{30ff}\x{4e00}-\x{9fff}\x{ff00}-\x{ffef}\x{3000}-\x{303f}]/;
my $ident = qr/(?:\p{XID_Start}|_)\p{XID_Continue}*/;
my $escape = qr/\\(?:[nrt0"'\\]|x[0-9a-fA-F]{2}|u\{[0-9a-fA-F][0-9a-fA-F_]*\})/;
my %closing = ('(' => ')', '[' => ']', '{' => '}');

sub lex {
    my ($path, $source) = @_;
    my (@tokens, @groups, %end);
    my $line = 1;
    $source =~ /\A\x{feff}?(?:\#!(?!\[)[^\n]*)?/gc;  # optional BOM and shebang
    while (pos($source) < length($source)) {
        my ($text, $violation);
        my $start = pos($source);
        if ($source =~ /\G(?:\p{Pattern_White_Space}+|\/\/[^\n]*)/gc) {
            # Whitespace and line comments (including doc comments).
        } elsif ($source =~ m{\G/\*}gc) {
            my $depth = 1;
            while ($depth && $source =~ m{/\*|\*/}gc) {
                $depth += $& eq '/*' ? 1 : -1;
            }
            die "$path:$line: unterminated block comment\n" if $depth;
        } elsif ($source =~ /\G(?:br|cr|r)(\x23*)"/gc) {
            my $close = '"' . $1;
            my $at = index($source, $close, pos($source));
            die "$path:$line: unterminated raw string\n" if $at < 0;
            $violation = substr($source, pos($source), $at - pos($source)) =~ $japanese;
            pos($source) = $at + length($close);
            $text = '<string>';
        } elsif ($source =~ /\G[bc]?"((?:[^"\\]|$escape|\\\r?\n)*)"/gc) {
            my $value = $1;
            # Interpret Unicode escapes, but not an escaped backslash followed by `u`.
            $value =~ s{\\u\{([0-9a-fA-F][0-9a-fA-F_]*)\}|$escape}{
                if (defined $1) {
                    (my $digits = $1) =~ s/_//g;
                    die "$path:$line: invalid Unicode escape\n" if length($digits) > 6;
                    my $code = hex($digits);
                    die "$path:$line: invalid Unicode escape\n"
                        if $code > 0x10ffff || ($code >= 0xd800 && $code <= 0xdfff);
                    chr($code);
                } else { '' }
            }ge;
            $violation = $value =~ $japanese;
            $text = '<string>';
        } elsif ($source =~ /\G(?:b?'(?:[^'\\\r\n\t]|$escape)'|'$ident(?![\p{XID_Continue}']))/gc) {
            # A char (including '"'), a lifetime, or a loop label; none are strings.
            $text = '<char or lifetime>';
        } elsif ($source =~ /\G(?:r\x23)?$ident/gc || $source =~ /\G[0-9]+(?:[eE][+-])?/gc
            || $source =~ /\G[][{}()#!=:;,.?+*\/%&|^~<>\$@-]/gc) {
            $text = $&;
        } else {
            die "$path:$line: cannot lex Rust source (invalid token or literal)\n";
        }
        if (defined $text) {
            if (exists $closing{$text}) {
                push @groups, scalar @tokens;
            } elsif ($text =~ /\A[)\]}]\z/) {
                my $open = pop @groups;
                die "$path:$line: mismatched delimiter\n"
                    unless defined $open && $closing{$tokens[$open][0]} eq $text;
                $end{$open} = scalar @tokens;
            }
            push @tokens, [$text, $line, $violation];
        }
        $line += substr($source, $start, pos($source) - $start) =~ tr/\n/\n/;
    }
    die "$path:$tokens[$groups[-1]][1]: unclosed delimiter\n" if @groups;
    return (\@tokens, \%end);
}

# Only skip a recognized item. In particular a braced expression inside a const
# initializer is not the item's end, nor is a semicolon inside a function body.
sub item_end {
    my ($tokens, $end, $i) = @_;
    my $at = sub { $_[0] < @$tokens ? $tokens->[$_[0]][0] : '' };
    if ($at->($i) eq 'pub') {
        ++$i;
        $i = $end->{$i} + 1 if $at->($i) eq '(';
    }
    while ($at->($i) =~ /\A(?:async|unsafe|default|auto)\z/
        || ($at->($i) eq 'const' && $at->($i + 1) =~ /\A(?:fn|unsafe|extern)\z/)) {
        ++$i;
    }
    if ($at->($i) eq 'extern' && $at->($i + 1) ne 'crate') {
        ++$i;
        ++$i if $at->($i) eq '<string>';
        # An extern block itself is an item, as is an extern function.
        return $end->{$i} if $at->($i) eq '{';
    }
    my $body = $at->($i) =~ /\A(?:enum|fn|impl|macro|macro_rules|mod|struct|trait|union)\z/;
    unless ($body || $at->($i) =~ /\A(?:const|extern|static|type|use)\z/) {
        # Item-position macro invocations use a braced body or end in `;`.
        $i += 2 while $at->($i) =~ /\A(?:r#)?$ident\z/
            && $at->($i + 1) eq ':' && $at->($i + 2) eq ':';
        if ($at->($i) =~ /\A(?:r#)?$ident\z/ && $at->($i + 1) eq '!' && exists $end->{$i + 2}) {
            my $last = $end->{$i + 2};
            return $last + 1 if $at->($last + 1) eq ';';
            return $last if $at->($i + 2) eq '{';
        }
        return undef;
    }
    my $angles = 0;
    for (; $i < @$tokens; ++$i) {
        my $token = $at->($i);
        return $i if $token eq ';';
        return $end->{$i} if $body && !$angles && $token eq '{';
        return undef if $token =~ /\A[)\]}]\z/;
        # A const generic argument can put braces in an item's signature.
        ++$angles if $body && $token eq '<';
        --$angles if $angles && $token eq '>' && $at->($i - 1) ne '-';
        $i = $end->{$i} if exists $end->{$i};
    }
    return undef;
}

sub scan {
    my ($file) = @_;
    open my $fh, '<:raw', $file or die "$file: $!\n";
    local $/;
    local $! = 0;
    my $bytes = <$fh>;
    die "$file: $!\n" if $!;
    close $fh or die "$file: $!\n";
    my $source = eval { decode('UTF-8', $bytes // '', FB_CROAK) };
    die "$file: invalid UTF-8: $@" if $@;
    my ($tokens, $end) = lex($file, $source);
    my $clean = 1;
    for (my $i = 0; $i < @$tokens; ++$i) {
        if ($tokens->[$i][0] eq '#' && $i + 1 < @$tokens && $tokens->[$i + 1][0] eq '[') {
            my ($j, $test_only) = ($i, 0);
            while ($j + 1 < @$tokens && $tokens->[$j][0] eq '#' && $tokens->[$j + 1][0] eq '[') {
                my $last = $end->{$j + 1};
                my $attr = join ' ', map { $_->[0] } @$tokens[$j + 2 .. $last - 1];
                $test_only ||= $attr eq 'cfg ( test )' || $attr =~ /\Acfg \( all \( test , .*\) \)\z/;
                $j = $last + 1;
            }
            my $last = $test_only ? item_end($tokens, $end, $j) : undef;
            if (defined $last) {
                $i = $last;
                next;
            }
        }
        if ($tokens->[$i][2]) {
            print STDERR "$file:$tokens->[$i][1]: Japanese text in GUI string literal\n";
            $clean = 0;
        }
    }
    return $clean;
}

my @files;
find({
    no_chdir => 1,
    wanted => sub {
        my $path = $File::Find::name;
        if (-d $path && $path =~ m{/(?:tests|shell_tests)\z}) {
            $File::Find::prune = 1;
            return;
        }
        return unless $path =~ /\.rs\z/ && !-d $path;
        return if $path =~ m{/(?:tests|[^/]*_tests)\.rs\z} || $path eq "$root/model/failure_text.rs";
        push @files, $path;
    },
}, $root);

my $ok = 1;
for my $path (sort @files) {
    $ok = 0 unless scan($path);
}
exit($ok ? 0 : 1);
PERL

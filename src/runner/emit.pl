# Controller-owned. Write a batch of bounded binary records to the pass stream.
use strict;
use warnings;
use Errno qw(ENOENT);

binmode STDOUT, ':raw';
$| = 1;

sub feedback_paths {
    my ($path) = @_;
    my ($stem) = $path =~ m{\A/out/(.+)\.aux\z};
    my %artifacts = map { ("$stem$_", 1) } qw(.aux .pdf .log .fls .synctex.gz);
    my $small = 1;
    my ($aux, $entries, $bytes) = (undef, 0, 0);
    my @directories = ('.');
    my @files;
    while (@directories) {
        my $parent = pop @directories;
        opendir my $out, "/out/$parent" or return;
        while (1) {
            local $! = 0;
            my $entry = readdir $out;
            return if !defined($entry) && $!;
            last unless defined $entry;
            next if $entry eq '.' || $entry eq '..';
            return if ++$entries > 4096;
            my $relative = "$parent/$entry";
            my @info = lstat "/out/$relative";
            return unless @info;

            if ($parent ne '.' || !$artifacts{$entry} || !-f _) {
                $small = 0;
            } elsif ($entry eq "$stem.aux") {
                $aux = $info[7];
            }
            if (-d _) {
                push @directories, $relative;
            } elsif (-f _ && $entry =~ /\.(?:aux|toc|lof|lot|out|bbl|bcf|idx|ind|run\.xml)\z/) {
                $bytes += length($relative) + 1;
                return if $bytes > 65536;
                push @files, $relative;
            }
        }
    }
    return [$small && defined($aux) && $aux <= 65536, \@files];
}

while (@ARGV) {
    my ($name, $path, $cap, $prefix) = splice @ARGV, 0, 4;
    if ($name eq 'auto-feedback') {
        my $feedback = feedback_paths($path);
        if ($feedback && $feedback->[0]) {
            $name = 'root-aux';
            $cap = 65536;
        } else {
            $name = 'feedback';
            $path = '/tmp/hlatex/state.tar';
            my $files = $feedback && $feedback->[1];
            if (!$files || !@$files || system('/usr/bin/tar', '-C', '/out', '-cf', $path, '--', @$files) != 0) {
                system('/bin/sh', '/mnt/capture.sh', 'archive-feedback') == 0
                    or die "cannot pack feedback archive\n";
            }
        }
    }
    my @info = lstat $path;
    if (!@info) {
        next if $! == ENOENT;
        die "cannot stat $name: $!\n";
    }
    die "invalid $name artifact\n" if -l _ || !-f _;
    my $size = $info[7];
    if ($size > $cap) {
        if ($prefix ne 'yes') {
            print "L $name\n" or die "cannot write artifact limit: $!\n";
            next;
        }
        $size = $cap;
    }
    print "F $name $size\n" or die "cannot write artifact header: $!\n";
    next if !$size;

    open my $file, '<:raw', $path or die "cannot open $name: $!\n";
    my $left = $size;
    while ($left > 0) {
        my $length = read $file, my $buffer, $left < 65536 ? $left : 65536;
        die "cannot read complete $name artifact\n" unless $length;
        print $buffer or die "cannot write $name: $!\n";
        $left -= $length;
    }
}

<?php

use Illuminate\Auth\GenericUser;
use Illuminate\Http\Request;
use Orchestra\Testbench\TestCase;
use ProtoneMedia\LaravelFFMpeg\Exceptions\MediaException;
use ProtoneMedia\LaravelFFMpeg\Http\HlsPresentation;
use ProtoneMedia\LaravelFFMpeg\Support\FFMpeg;
use ProtoneMedia\LaravelFFMpeg\Support\Hls;
use ProtoneMedia\LaravelFFMpeg\Support\ServiceProvider;
use Symfony\Component\HttpFoundation\StreamedResponse;

final class ReplayTest extends TestCase
{
    protected function getPackageProviders($app): array
    {
        return [ServiceProvider::class];
    }

    protected function defineEnvironment($app): void
    {
        $config = $app['config'];
        $config->set('app.key', 'base64:'.base64_encode(random_bytes(32)));
        foreach (['inputs', 'php'] as $name) {
            $config->set("filesystems.disks.$name", [
                'driver' => 'local', 'root' => getenv('PARITY_WORK')."/$name", 'throw' => true,
            ]);
        }
    }

    public function test_replay(): void
    {
        $root = getenv('PARITY_WORK');
        $cases = json_decode(file_get_contents("$root/inputs/cases.json"), true, flags: JSON_THROW_ON_ERROR);
        $media = FFMpeg::disk('inputs')->open('color-bars.webm');

        foreach ($cases['posters'] as $case) {
            $dest = "$root/php/".$case['id'];
            try {
                $bytes = $media->frame(at: $case['at'])->outputOptions(['-q:v', '3'])->get();
                file_put_contents("$dest.jpg", $bytes);
            } catch (MediaException $e) {
                if ($e->phase !== 'probing' || $e->category !== 'duration') {
                    throw $e;
                }
                file_put_contents("$dest.error", 'duration');
            }
        }

        foreach ($cases['exports'] as $case) {
            $name = $case['id'].'.mkv';
            FFMpeg::disk('inputs')->open($name)->export()
                ->resize(height: $case['height'])->video('ffv1')->audio('pcm_s16le')
                ->toDisk('php')->save($name);
        }

        $files = [];
        foreach (['master.m3u8' => 'hls-master', 'variant.m3u8' => 'hls-playlist', 'part.m4s' => 'hls-segment'] as $path => $role) {
            $files[] = ['disk' => 'inputs', 'path' => $path, 'role' => $role];
        }
        $inventory = new HlsPresentation($files, HlsPresentation::id('inputs', 'master.m3u8'));
        Hls::define('lesson', resolve: fn () => $inventory, authorize: fn (Request $request) => $request->user()?->getAuthIdentifier() === 42);
        Hls::routes('/lesson', name: 'lesson.hls', playback: 'lesson');
        $this->actingAs(new GenericUser(['id' => 42]));
        $url = Hls::url('lesson.hls', [], expires: now()->addMinutes(5));

        for ($i = 0; $i < 2; $i++) {
            $this->assertSigned($url);
            $response = $this->get($url)->assertOk()->assertHeader('Content-Type', 'application/vnd.apple.mpegurl');
            $playlist = $response->getContent();
            $response->assertHeader('Content-Length', (string) strlen($playlist));
            $links = preg_grep('/^[^#\s]/', explode("\n", $playlist));
            $this->assertCount(1, $links);
            $url = reset($links);
        }
        $this->assertSigned($url);

        $results = [];
        foreach ($cases['requests'] as $case) {
            $headers = isset($case['range']) ? ['Range' => $case['range']] : [];
            $response = $this->call($case['method'], $url, server: $this->transformHeadersToServerVars($headers));
            $body = $response->baseResponse instanceof StreamedResponse ? $response->streamedContent() : $response->getContent();
            $results[] = [
                'id' => $case['id'], 'status' => $response->getStatusCode(), 'type' => $response->headers->get('Content-Type'),
                'range' => $response->headers->get('Content-Range'), 'length' => $response->headers->get('Content-Length'),
                'accept' => $response->headers->get('Accept-Ranges'), 'body' => array_values(unpack('C*', $body)),
            ];
        }
        file_put_contents("$root/php/http.json", json_encode($results, JSON_THROW_ON_ERROR));
    }

    private function assertSigned(string $url): void
    {
        parse_str(parse_url($url, PHP_URL_QUERY) ?? '', $query);
        $this->assertNotEmpty($query['signature'] ?? null);
    }
}

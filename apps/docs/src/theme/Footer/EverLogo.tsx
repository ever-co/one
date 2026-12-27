import React from 'react';
import { EVER_MARK } from '../everMark';

export default function EverLogo({ className }: Readonly<{ className?: string }>) {
	return (
		<a
			href="https://github.com/ever-co/one"
			target="_blank"
			rel="noopener noreferrer"
			className={`flex items-center gap-2 ${className || ''}`}
			style={{ opacity: 0.4 }}
			aria-label="Ever on GitHub"
		>
			<svg
				width={72}
				height={17}
				viewBox="0 0 72 17"
				fill="none"
				role="img"
				aria-label="Ever"
				xmlns="http://www.w3.org/2000/svg"
			>
				<path fillRule="evenodd" clipRule="evenodd" fill="currentColor" d={EVER_MARK} />
			</svg>
		</a>
	);
}
